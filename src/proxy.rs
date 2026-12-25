//! `bentod proxy`: publishes the websites of VMs.
//!
//! It speaks plain HTTP behind a TLS terminator and routes on the host name.
//! `NAME.<instance_domain>` goes to that VM: on the main port to the VM's own
//! HTTP port, and on a high port to the same port. `<base_domain>` goes to the
//! control plane.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::response::{Html, IntoResponse};
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::body::{Body as _, Incoming};
use hyper::service::service_fn;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::config::Config;
use crate::error::{Context, Result};
use crate::pages;
use crate::store::Store;
use crate::types::{State, Time, Visibility, Vm, VmId};

/// How often an open WebSocket is checked for access that ended.
const RECHECK_EVERY: Duration = Duration::from_secs(30);
/// How stale `last_seen_at` may get. Writing it for every request would make
/// every request a database write.
const SEEN_EVERY: Duration = Duration::from_secs(60);
/// The largest body the control plane is sent. Its routes take small JSON and
/// forms, and an SSH key is the longest thing a person pastes into one.
const BODY_LIMIT: usize = 64 << 10;
/// How long a visitor has to send all of it.
const BODY_DEADLINE: Duration = Duration::from_secs(10);

struct Proxy {
    config: Config,
    store: Store,
    client: Client<HttpConnector, Body>,
    control: SocketAddr,
}

pub async fn serve(config: Config) -> Result<()> {
    let mut control = config.listen.http;
    if control.ip().is_unspecified() {
        control.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    }
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(Duration::from_secs(3)));
    connector.set_nodelay(true);
    let store = Store::open(&config.db_path)?;
    let client = Client::builder(TokioExecutor::new()).build(connector);
    let proxy = Arc::new(Proxy { config, store, client, control });

    // One listener for each port, about 7000. The default limit is 1024.
    crate::raise_file_limit()?;
    let listen = &proxy.config.listen;
    if !listen.https.ip().is_loopback() {
        tracing::warn!(address = %listen.https, "the proxy speaks plain HTTP; keep it behind a TLS terminator");
    }
    let main = TcpListener::bind(listen.https).await;
    let mut listeners = vec![main.with_context(|| format!("listen on {}", listen.https))?];
    for port in listen.proxy_port_min..=listen.proxy_port_max {
        match TcpListener::bind((listen.https.ip(), port)).await {
            Ok(listener) => listeners.push(listener),
            // One port that something else holds must not close the others.
            Err(error) => tracing::warn!(port, "this port is not published: {error}"),
        }
    }
    tracing::info!(main = %listen.https, ports = listeners.len(), "proxy listening");

    let (stop, stopping) = watch::channel(false);
    for listener in listeners {
        tokio::spawn(accept(Arc::clone(&proxy), listener, stopping.clone()));
    }
    drop(stopping);
    crate::shutdown().await;
    let _ = stop.send(true);
    // Every connection holds a receiver until it is done.
    let _ = tokio::time::timeout(Duration::from_secs(5), stop.closed()).await;
    Ok(())
}

async fn accept(proxy: Arc<Proxy>, listener: TcpListener, mut stopping: watch::Receiver<bool>) {
    let Ok(port) = listener.local_addr().map(|address| address.port()) else { return };
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = stopping.changed() => return,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                // Out of file descriptors, for example. Others may close.
                tracing::warn!(port, "accept: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let proxy = Arc::clone(&proxy);
        let service = service_fn(move |request: Request<Incoming>| {
            let proxy = Arc::clone(&proxy);
            async move {
                Ok::<_, std::convert::Infallible>(
                    proxy.handle(request.map(Body::new), port, peer.ip()).await,
                )
            }
        });
        let connection = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(10))
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades();
        let mut stopping = stopping.clone();
        tokio::spawn(async move {
            tokio::pin!(connection);
            tokio::select! {
                _ = &mut connection => return,
                _ = stopping.changed() => connection.as_mut().graceful_shutdown(),
            }
            let _ = connection.await;
        });
    }
}

enum Verdict {
    Open,
    Hidden,
    SignIn,
    NotRunning,
}

impl Proxy {
    async fn handle(
        self: Arc<Self>,
        request: Request<Body>,
        port: u16,
        peer: IpAddr,
    ) -> Response<Body> {
        let host = host_of(&request);
        let name = host.rsplit_once(':').map_or(&*host, |(name, _)| name);
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        let main = port == self.config.listen.https.port();
        if name == self.config.base_domain {
            let control = self.control;
            return if main { self.send(request, control, None).await } else { hidden() };
        }
        let label = name.strip_suffix(&format!(".{}", self.config.instance_domain));
        let Some(label) = label.filter(|label| !label.contains('.')) else { return hidden() };
        let vm = match self.store.vm_named(label) {
            Ok(Some(vm)) => vm,
            Ok(None) => return hidden(),
            Err(error) => {
                tracing::error!("proxy: {error:#}");
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error\n").into_response();
            }
        };
        match self.verdict(&vm, main, request.headers()).await {
            Verdict::Open => {}
            Verdict::Hidden => return hidden(),
            Verdict::NotRunning => return unavailable(&vm),
            Verdict::SignIn => return self.sign_in(&request, &host),
        }
        let now = Time::now();
        if vm.last_seen_at.is_none_or(|seen| seen.after(SEEN_EVERY) < now) {
            let _ = self.store.touch(vm.uuid);
        }
        let target = SocketAddr::new(vm.address.into(), if main { vm.http_port } else { port });
        let request = forwarded(request, &host, peer);
        self.send(request, target, Some((vm, main))).await
    }

    /// Whether a visitor may open a VM's website now.
    async fn verdict(&self, vm: &Vm, main: bool, headers: &HeaderMap) -> Verdict {
        match vm.visibility {
            Visibility::Off => return Verdict::Hidden,
            // The high ports are for the people who may see the VM.
            Visibility::Public if main => {}
            _ => match self.may_visit(vm.uuid, headers).await {
                Some(StatusCode::NO_CONTENT) => {}
                Some(StatusCode::FORBIDDEN) => return Verdict::Hidden,
                _ => return Verdict::SignIn,
            },
        }
        if vm.state == State::Running { Verdict::Open } else { Verdict::NotRunning }
    }

    /// Asks the control plane, which has the sessions.
    async fn may_visit(&self, vm: VmId, headers: &HeaderMap) -> Option<StatusCode> {
        let mut request = Request::get(format!("http://{}/access/{vm}", self.control));
        for cookie in headers.get_all(header::COOKIE) {
            request = request.header(header::COOKIE, cookie);
        }
        let response = self.client.request(request.body(Body::empty()).ok()?);
        Some(tokio::time::timeout(Duration::from_secs(5), response).await.ok()?.ok()?.status())
    }

    fn sign_in(&self, request: &Request<Body>, host: &str) -> Response<Body> {
        let path = request.uri().path_and_query().map_or("/", |path| path.as_str());
        let next = format!("https://{host}{path}");
        let next: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
        let login = format!("https://{}/login?next={next}", self.config.base_domain);
        (StatusCode::FOUND, [(header::LOCATION, login)]).into_response()
    }

    /// Forwards a request. `vm` is `None` for the control plane.
    async fn send(
        self: Arc<Self>,
        mut request: Request<Body>,
        target: SocketAddr,
        vm: Option<(Vm, bool)>,
    ) -> Response<Body> {
        let upgrade = upgrade_of(request.headers());
        let visitor = upgrade.is_some().then(|| hyper::upgrade::on(&mut request));
        // Kept to ask again while a WebSocket is open.
        let asked = request.headers().clone();
        if vm.is_some() {
            strip_credentials(request.headers_mut());
        } else {
            let whole = tokio::time::timeout(BODY_DEADLINE, read_whole(request));
            request = match whole.await.unwrap_or(Err(StatusCode::REQUEST_TIMEOUT)) {
                Ok(request) => request,
                // The rest of the body may still come, so this is the end.
                Err(status) => return (status, [(header::CONNECTION, "close")]).into_response(),
            };
        }
        clean(request.headers_mut(), upgrade.as_ref());
        let path = request.uri().path_and_query().map_or("/", |path| path.as_str());
        match format!("http://{target}{path}").parse::<Uri>() {
            Ok(uri) => *request.uri_mut() = uri,
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
        let mut response = match (self.client.request(request).await, &vm) {
            (Ok(response), _) => response,
            (Err(_), Some((vm, _))) => return unavailable(vm),
            (Err(error), None) => {
                tracing::warn!("the control plane does not answer: {error}");
                return (StatusCode::BAD_GATEWAY, "Bento is starting. Try again soon.\n")
                    .into_response();
            }
        };
        let switched = response.status() == StatusCode::SWITCHING_PROTOCOLS
            && upgrade_of(response.headers()) == upgrade;
        if let Some(visitor) = visitor.filter(|_| switched) {
            let server = hyper::upgrade::on(&mut response);
            tokio::spawn(async move {
                if let (Ok(visitor), Ok(server)) = tokio::join!(visitor, server) {
                    let (mut visitor, mut server) = (TokioIo::new(visitor), TokioIo::new(server));
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut visitor, &mut server) => {}
                        () = self.access_ends(vm, &asked) => {}
                    }
                }
            });
        }
        clean(response.headers_mut(), upgrade.as_ref().filter(|_| switched));
        response.map(Body::new)
    }

    /// Returns when an open connection to a VM is no longer allowed.
    async fn access_ends(&self, vm: Option<(Vm, bool)>, headers: &HeaderMap) {
        let Some((vm, main)) = vm else { return std::future::pending().await };
        loop {
            tokio::time::sleep(RECHECK_EVERY).await;
            // A database error is not a reason to cut someone off.
            let Ok(now) = self.store.vm_named(&vm.name) else { continue };
            let Some(now) = now.filter(|now| now.uuid == vm.uuid) else { return };
            if !matches!(self.verdict(&now, main, headers).await, Verdict::Open) {
                return;
            }
        }
    }
}

/// Reads all of a request for the control plane, before a connection to it is
/// used. It has few file descriptors, and a body that never comes would hold
/// one. Here it holds only the proxy's. A VM's requests stay streamed: people
/// upload large files to their sites.
async fn read_whole(request: Request<Body>) -> Result<Request<Body>, StatusCode> {
    let (mut head, mut body) = request.into_parts();
    let too_large = StatusCode::PAYLOAD_TOO_LARGE;
    if body.size_hint().lower() > BODY_LIMIT as u64 {
        return Err(too_large);
    }
    // Copied as it comes. A piece that is kept holds its whole read buffer, so
    // a body sent a byte at a time would take thousands of times its size.
    let mut whole = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(|_| StatusCode::BAD_REQUEST)?.into_data() else { continue };
        if whole.len() + data.len() > BODY_LIMIT {
            return Err(too_large);
        }
        whole.extend_from_slice(&data);
    }
    // The client writes the true length, also for a body that came in chunks.
    head.headers.remove(header::CONTENT_LENGTH);
    Ok(Request::from_parts(head, Body::from(whole)))
}

fn hidden() -> Response<Body> {
    let headers = [(header::CACHE_CONTROL, "no-store")];
    (StatusCode::NOT_FOUND, headers, Html(pages::nothing_here())).into_response()
}

fn unavailable(vm: &Vm) -> Response<Body> {
    let headers = [(header::CACHE_CONTROL, "no-store"), (header::RETRY_AFTER, "5")];
    (StatusCode::SERVICE_UNAVAILABLE, headers, Html(pages::unavailable(vm))).into_response()
}

fn host_of(request: &Request<Body>) -> String {
    let header = request.headers().get(header::HOST).and_then(|host| host.to_str().ok());
    header
        .map(str::to_owned)
        .or_else(|| Some(request.uri().authority()?.to_string()))
        .unwrap_or_default()
}

/// Tells the VM who asked and how. Only the TLS terminator, which is on this
/// machine, is believed about what came before it.
fn forwarded(mut request: Request<Body>, host: &str, peer: IpAddr) -> Request<Body> {
    let headers = request.headers_mut();
    let text = |headers: &HeaderMap, name: &str| -> Option<String> {
        let values: Vec<&str> =
            headers.get_all(name).iter().filter_map(|value| value.to_str().ok()).collect();
        (peer.to_canonical().is_loopback() && !values.is_empty()).then(|| values.join(", "))
    };
    let scheme = match text(headers, "x-forwarded-proto") {
        Some(scheme) if scheme.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    let chain = match text(headers, "x-forwarded-for") {
        Some(chain) => format!("{chain}, {peer}"),
        None => peer.to_string(),
    };
    headers.remove("forwarded");
    for (name, value) in
        [("x-forwarded-proto", scheme), ("x-forwarded-for", &chain), ("x-forwarded-host", host)]
    {
        match HeaderValue::from_str(value) {
            Ok(value) => headers.insert(HeaderName::from_static(name), value),
            Err(_) => headers.remove(name),
        };
    }
    request
}

/// Removes Bento's own cookies: a VM must not learn a visitor's session.
fn strip_credentials(headers: &mut HeaderMap) {
    let kept: Vec<HeaderValue> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| {
            let Ok(text) = value.to_str() else {
                // Not text, so it cannot hold one of ours... unless it hides
                // one, and then losing it is the right answer too.
                return None;
            };
            let kept: Vec<&str> =
                text.split(';').map(str::trim).filter(|pair| !pair.starts_with("bento_")).collect();
            HeaderValue::from_str(&kept.join("; ")).ok().filter(|value| !value.is_empty())
        })
        .collect();
    headers.remove(header::COOKIE);
    for value in kept {
        headers.append(header::COOKIE, value);
    }
}

fn upgrade_of(headers: &HeaderMap) -> Option<HeaderValue> {
    tokens(headers).contains("upgrade").then(|| headers.get(header::UPGRADE).cloned()).flatten()
}

/// The names in the `Connection` header.
fn tokens(headers: &HeaderMap) -> HashSet<String> {
    let values = headers.get_all(header::CONNECTION).iter().filter_map(|value| value.to_str().ok());
    values
        .flat_map(|value| value.split(','))
        .map(|token| token.trim().to_ascii_lowercase())
        .collect()
}

/// Removes the headers that describe one connection, not the message. An
/// upgrade is put back.
fn clean(headers: &mut HeaderMap, upgrade: Option<&HeaderValue>) {
    let named = tokens(headers);
    let fixed = [
        "connection",
        "proxy-connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    for name in named.iter().map(String::as_str).chain(fixed) {
        headers.remove(name);
    }
    if let Some(protocol) = upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, protocol.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn a_vm_never_sees_bento_cookies() {
        let mut sent =
            headers(&[("cookie", "a=1; bento_session=secret; b=2"), ("cookie", "bento_login=x")]);
        strip_credentials(&mut sent);
        let cookies: Vec<_> = sent.get_all("cookie").iter().collect();
        assert_eq!(cookies, ["a=1; b=2"]);
    }

    #[test]
    fn connection_headers_stop_here_and_an_upgrade_goes_on() {
        let mut sent =
            headers(&[("connection", "Upgrade, X-Hop"), ("upgrade", "websocket"), ("x-hop", "1")]);
        let upgrade = upgrade_of(&sent);
        clean(&mut sent, upgrade.as_ref());
        assert_eq!(sent, headers(&[("connection", "upgrade"), ("upgrade", "websocket")]));
        clean(&mut sent, None);
        assert!(sent.is_empty());
    }

    #[test]
    fn only_the_local_terminator_is_believed() {
        let request = || {
            let mut request = Request::new(Body::empty());
            *request.headers_mut() = headers(&[
                ("x-forwarded-for", "9.9.9.9"),
                ("x-forwarded-proto", "https"),
                ("forwarded", "x"),
            ]);
            request
        };
        let near = forwarded(request(), "a.example", "127.0.0.1".parse().unwrap());
        assert_eq!(near.headers()["x-forwarded-for"], "9.9.9.9, 127.0.0.1");
        assert_eq!(near.headers()["x-forwarded-proto"], "https");
        let far = forwarded(request(), "a.example", "192.168.1.5".parse().unwrap());
        assert_eq!(far.headers()["x-forwarded-for"], "192.168.1.5");
        assert_eq!(far.headers()["x-forwarded-proto"], "http");
        assert_eq!(far.headers()["x-forwarded-host"], "a.example");
        assert!(!far.headers().contains_key("forwarded"));
    }
}
