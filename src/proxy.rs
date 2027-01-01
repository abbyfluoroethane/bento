//! `bentod proxy`: publishes the websites of VMs behind a TLS terminator.

use std::collections::HashMap;
use std::fmt::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, LockResult, PoisonError, RwLock};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    response::{Html, IntoResponse},
};
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::{
    body::{Body as _, Incoming},
    service::service_fn,
};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, sync::Notify};

use crate::config::Config;
use crate::error::{Context, Result};
use crate::{
    pages,
    store::Store,
    types::{State, Time, Visibility, VmId},
};

const VERDICT_TTL: Duration = Duration::from_secs(2);
const BODY_LIMIT: usize = 64 << 10;
const BODY_DEADLINE: Duration = Duration::from_secs(10);
const HOP_BY_HOP: [HeaderName; 9] = [
    header::CONNECTION,
    HeaderName::from_static("proxy-connection"),
    HeaderName::from_static("keep-alive"),
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

struct Route {
    id: VmId,
    name: String,
    address: Ipv4Addr,
    port: u16,
    state: State,
    visibility: Visibility,
    touched: AtomicI64,
}

#[derive(Clone, Copy)]
enum Verdict {
    Open,
    Hidden,
    SignIn,
    NotRunning,
    BadGateway,
}

#[derive(Default)]
struct ProxyCache {
    version: u64,
    routes: HashMap<String, Option<Arc<Route>>>,
    verdicts: HashMap<(VmId, [u8; 32]), (Verdict, Instant)>,
}

struct Proxy {
    config: Config,
    store: Store,
    client: Client<HttpConnector, Body>,
    control: SocketAddr,
    cache: RwLock<ProxyCache>,
    stop: Notify,
    stopped: AtomicBool,
    active: AtomicUsize,
    drained: Notify,
}

struct Active(Arc<Proxy>);
impl Drop for Active {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.drained.notify_waiters();
        }
    }
}

fn unpoison<T>(r: LockResult<T>) -> T {
    r.unwrap_or_else(PoisonError::into_inner)
}

pub async fn serve(config: Config) -> Result<()> {
    let control = config.control_address();
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(Duration::from_secs(3)));
    connector.set_nodelay(true);
    let client = Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_max_idle_per_host(64)
        .build(connector);
    let proxy = Arc::new(Proxy {
        store: Store::open(&config.db_path)?,
        config,
        client,
        control,
        cache: RwLock::default(),
        stop: Notify::new(),
        stopped: AtomicBool::new(false),
        active: AtomicUsize::new(0),
        drained: Notify::new(),
    });
    crate::raise_file_limit()?;
    let listen = &proxy.config.listen;
    if !listen.https.ip().is_loopback() {
        tracing::warn!(address = %listen.https, "the proxy speaks plain HTTP; keep it behind a TLS terminator");
    }
    let main = TcpListener::bind(listen.https)
        .await
        .with_context(|| format!("listen on {}", listen.https))?;
    let mut listeners = vec![main];
    for port in listen.proxy_port_min..=listen.proxy_port_max {
        match TcpListener::bind((listen.https.ip(), port)).await {
            Ok(l) => listeners.push(l),
            Err(error) => tracing::warn!(port, "this port is not published: {error}"),
        }
    }
    tracing::info!(main = %listen.https, ports = listeners.len(), "proxy listening");
    for listener in listeners {
        tokio::spawn(accept(Arc::clone(&proxy), listener));
    }
    crate::shutdown().await;
    proxy.stopped.store(true, Ordering::Release);
    proxy.stop.notify_waiters();
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while proxy.active.load(Ordering::Acquire) > 0 {
            let n = proxy.drained.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if proxy.active.load(Ordering::Acquire) == 0 {
                break;
            }
            n.await;
        }
    })
    .await;
    Ok(())
}

async fn accept(proxy: Arc<Proxy>, listener: TcpListener) {
    let Ok(port) = listener.local_addr().map(|a| a.port()) else { return };
    loop {
        let accepted =
            tokio::select! { biased; () = proxy.stopped() => return, r = listener.accept() => r };
        let (stream, peer) = match accepted {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!(port, "accept: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let svc_proxy = Arc::clone(&proxy);
        let service = service_fn(move |req: Request<Incoming>| {
            let proxy = Arc::clone(&svc_proxy);
            async move {
                Ok::<_, std::convert::Infallible>(
                    proxy.handle(req.map(Body::new), port, peer.ip()).await,
                )
            }
        });
        let conn = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(10))
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades();
        proxy.active.fetch_add(1, Ordering::AcqRel);
        let guard = Active(Arc::clone(&proxy));
        tokio::spawn(async move {
            let _guard = guard;
            tokio::pin!(conn);
            tokio::select! {
                biased;
                () = _guard.0.stopped() => { conn.as_mut().graceful_shutdown(); let _ = conn.await; }
                _ = &mut conn => {}
            }
        });
    }
}

impl Proxy {
    async fn stopped(&self) {
        let n = self.stop.notified();
        tokio::pin!(n);
        n.as_mut().enable();
        if !self.stopped.load(Ordering::Acquire) {
            n.await;
        }
    }

    fn vm_named(&self, label: &str) -> Result<(Option<Arc<Route>>, u64)> {
        let ver = self.store.version();
        {
            let cache = unpoison(self.cache.read());
            if cache.version == ver
                && let Some(found) = cache.routes.get(label)
            {
                return Ok((found.clone(), ver));
            }
        }
        let route = self.store.vm_named(label)?.map(|vm| {
            Arc::new(Route {
                id: vm.uuid,
                name: vm.name,
                address: vm.address,
                port: vm.http_port,
                state: vm.state,
                visibility: vm.visibility,
                touched: AtomicI64::new(vm.last_seen_at.map_or(0, |t| t.0.unix_timestamp())),
            })
        });
        if self.store.version() == ver {
            let mut cache = unpoison(self.cache.write());
            if cache.version != ver {
                cache.routes.clear();
                cache.verdicts.clear();
                cache.version = ver;
            }
            if cache.routes.len() >= 4096 && !cache.routes.contains_key(label) {
                cache.routes.clear();
            }
            cache.routes.insert(label.to_owned(), route.clone());
        }
        Ok((route, ver))
    }

    fn maybe_touch(self: &Arc<Self>, route: &Route) {
        let now = Time::now().0.unix_timestamp();
        let last = route.touched.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 60 {
            return;
        }
        if route.touched.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            let (proxy, id) = (Arc::clone(self), route.id);
            tokio::spawn(async move {
                let _ = proxy.store.touch(id);
            });
        }
    }

    async fn handle(
        self: Arc<Self>,
        req: Request<Body>,
        port: u16,
        peer: IpAddr,
    ) -> Response<Body> {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .map(str::to_owned)
            .or_else(|| Some(req.uri().authority()?.to_string()))
            .unwrap_or_default();
        let bare = host.split_once(':').map_or(&*host, |(h, _)| h).trim_end_matches('.');
        let main = port == self.config.listen.https.port();
        if bare.eq_ignore_ascii_case(&self.config.base_domain) {
            let control = self.control;
            return if main { self.send(req, control, None, None).await } else { hidden() };
        }
        let Some(label) = self.config.vm_label(&host) else { return hidden() };
        let (route, ver) = match self.vm_named(&label) {
            Ok((Some(route), ver)) => (route, ver),
            Ok((None, _)) => return hidden(),
            Err(error) => {
                tracing::error!("proxy: {error:#}");
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error\n").into_response();
            }
        };
        let needs_cookie = !(route.visibility == Visibility::Public && main)
            || upgrade_of(req.headers()).is_some();
        let cookie = needs_cookie.then(|| extract_cookie(req.headers())).flatten();
        match self.verdict(&route, main, cookie.as_ref(), ver).await {
            Verdict::Open => {}
            Verdict::Hidden => return hidden(),
            Verdict::NotRunning => return self.unavailable(&route),
            Verdict::SignIn => {
                let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
                let next: String = url::form_urlencoded::byte_serialize(
                    format!("https://{host}{path}").as_bytes(),
                )
                .collect();
                return (
                    StatusCode::FOUND,
                    [(
                        header::LOCATION,
                        format!("https://{}/login?next={next}", self.config.base_domain),
                    )],
                )
                    .into_response();
            }
            Verdict::BadGateway => return control_unavailable(),
        }
        self.maybe_touch(&route);
        let target = SocketAddr::new(route.address.into(), if main { route.port } else { port });
        self.send(forwarded(req, &host, peer), target, Some((route, main)), cookie).await
    }

    async fn verdict(
        &self,
        route: &Route,
        main: bool,
        cookie: Option<&HeaderValue>,
        ver: u64,
    ) -> Verdict {
        match route.visibility {
            Visibility::Off => return Verdict::Hidden,
            Visibility::Public if main => {}
            _ => {
                let key: (VmId, [u8; 32]) = (
                    route.id,
                    Sha256::digest(cookie.map_or(&b""[..], HeaderValue::as_bytes)).into(),
                );
                let cached = {
                    let c = unpoison(self.cache.read());
                    (c.version == ver)
                        .then(|| {
                            c.verdicts
                                .get(&key)
                                .filter(|(_, t)| t.elapsed() < VERDICT_TTL)
                                .map(|&(v, _)| v)
                        })
                        .flatten()
                };
                let access = if let Some(v) = cached {
                    v
                } else {
                    let mut req =
                        Request::get(format!("http://{}/access/{}", self.control, route.id));
                    if let Some(cookie) = cookie {
                        req = req.header(header::COOKIE, cookie);
                    }
                    let status = if let Ok(b) = req.body(Body::empty()) {
                        tokio::time::timeout(Duration::from_secs(5), self.client.request(b))
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .map(|r| r.status())
                    } else {
                        None
                    };
                    let v = match status {
                        Some(StatusCode::NO_CONTENT | StatusCode::OK) => Verdict::Open,
                        Some(StatusCode::UNAUTHORIZED) => Verdict::SignIn,
                        Some(StatusCode::FORBIDDEN) => Verdict::Hidden,
                        other => {
                            tracing::warn!(vm = %route.name, status = ?other, "access check to control plane failed");
                            return Verdict::BadGateway;
                        }
                    };
                    if self.store.version() == ver {
                        let mut c = unpoison(self.cache.write());
                        if c.version == ver {
                            if c.verdicts.len() >= 8192 && !c.verdicts.contains_key(&key) {
                                c.verdicts.retain(|_, (_, t)| t.elapsed() < VERDICT_TTL);
                                if c.verdicts.len() >= 8192 {
                                    c.verdicts.clear();
                                }
                            }
                            c.verdicts.insert(key, (v, Instant::now()));
                        }
                    }
                    v
                };
                if !matches!(access, Verdict::Open) {
                    return access;
                }
            }
        }
        if route.state == State::Running { Verdict::Open } else { Verdict::NotRunning }
    }

    fn unavailable(&self, route: &Route) -> Response<Body> {
        let Ok(vm) = self.store.vm(route.id) else { return hidden() };
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, "no-store"), (header::RETRY_AFTER, "5")],
            Html(pages::unavailable(&vm)),
        )
            .into_response()
    }

    async fn send(
        self: Arc<Self>,
        mut req: Request<Body>,
        target: SocketAddr,
        route: Option<(Arc<Route>, bool)>,
        cookie: Option<HeaderValue>,
    ) -> Response<Body> {
        let upgrade = upgrade_of(req.headers());
        let visitor = upgrade.is_some().then(|| hyper::upgrade::on(&mut req));
        if route.is_some() {
            strip_credentials(req.headers_mut());
        } else {
            req = match tokio::time::timeout(BODY_DEADLINE, read_whole(req))
                .await
                .unwrap_or(Err(StatusCode::REQUEST_TIMEOUT))
            {
                Ok(req) => req,
                Err(status) => return (status, [(header::CONNECTION, "close")]).into_response(),
            };
        }
        clean(req.headers_mut(), upgrade.as_ref());
        let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
        let Ok(uri) = format!("http://{target}{path}").parse::<Uri>() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        *req.uri_mut() = uri;
        let mut resp = match (self.client.request(req).await, &route) {
            (Ok(resp), _) => resp,
            (Err(_), Some((route, _))) => return self.unavailable(route),
            (Err(error), None) => {
                tracing::warn!("the control plane does not answer: {error}");
                return control_unavailable();
            }
        };
        let switched = resp.status() == StatusCode::SWITCHING_PROTOCOLS
            && upgrade_of(resp.headers()) == upgrade;
        if let Some(visitor) = visitor.filter(|_| switched) {
            let server = hyper::upgrade::on(&mut resp);
            tokio::spawn(async move {
                if let (Ok(visitor), Ok(server)) = tokio::join!(visitor, server) {
                    let (mut v, mut s) = (TokioIo::new(visitor), TokioIo::new(server));
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut v, &mut s) => {}
                        () = self.access_ends(route, cookie.as_ref()) => {}
                    }
                }
            });
        }
        clean(resp.headers_mut(), upgrade.as_ref().filter(|_| switched));
        resp.map(Body::new)
    }

    async fn access_ends(&self, route: Option<(Arc<Route>, bool)>, cookie: Option<&HeaderValue>) {
        let Some((route, main)) = route else { return std::future::pending().await };
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let Ok((now, ver)) = self.vm_named(&route.name) else { continue };
            let Some(now) = now.filter(|n| n.id == route.id) else { return };
            if !matches!(
                self.verdict(&now, main, cookie, ver).await,
                Verdict::Open | Verdict::BadGateway
            ) {
                return;
            }
        }
    }
}

async fn read_whole(req: Request<Body>) -> Result<Request<Body>, StatusCode> {
    let (mut head, mut body) = req.into_parts();
    if body.size_hint().lower() > BODY_LIMIT as u64 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let mut whole = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(|_| StatusCode::BAD_REQUEST)?.into_data() else { continue };
        if whole.len() + data.len() > BODY_LIMIT {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        whole.extend_from_slice(&data);
    }
    head.headers.remove(header::CONTENT_LENGTH);
    Ok(Request::from_parts(head, Body::from(whole)))
}

fn hidden() -> Response<Body> {
    (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")], Html(pages::nothing_here()))
        .into_response()
}
fn control_unavailable() -> Response<Body> {
    (StatusCode::BAD_GATEWAY, "Bento is starting. Try again soon.\n").into_response()
}

fn extract_cookie(headers: &HeaderMap) -> Option<HeaderValue> {
    let mut it = headers.get_all(header::COOKIE).iter();
    let first = it.next()?;
    let Some(second) = it.next() else { return Some(first.clone()) };
    let joined: Vec<_> =
        [first, second].into_iter().chain(it).filter_map(|v| v.to_str().ok()).collect();
    (!joined.is_empty()).then(|| HeaderValue::from_str(&joined.join("; ")).ok()).flatten()
}

fn forwarded(mut req: Request<Body>, host: &str, peer: IpAddr) -> Request<Body> {
    let h = req.headers_mut();
    let (scheme, chain) = if peer.to_canonical().is_loopback() {
        let mut p = h.get_all("x-forwarded-proto").iter().filter_map(|v| v.to_str().ok());
        let s = match (p.next(), p.next()) {
            (Some(v), None) if v.eq_ignore_ascii_case("https") => "https",
            _ => "http",
        };
        let mut chain = String::new();
        for v in h.get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok()) {
            if !chain.is_empty() {
                chain.push_str(", ");
            }
            chain.push_str(v);
        }
        if !chain.is_empty() {
            chain.push_str(", ");
        }
        let _ = write!(chain, "{peer}");
        (s, chain)
    } else {
        ("http", peer.to_string())
    };
    h.remove("forwarded");
    for (k, v) in
        [("x-forwarded-proto", scheme), ("x-forwarded-for", &chain), ("x-forwarded-host", host)]
    {
        match HeaderValue::from_str(v) {
            Ok(v) => h.insert(HeaderName::from_static(k), v),
            Err(_) => h.remove(k),
        };
    }
    req
}

fn strip_credentials(headers: &mut HeaderMap) {
    let dirty = headers
        .get_all(header::COOKIE)
        .iter()
        .any(|v| v.to_str().is_err() || v.as_bytes().windows(6).any(|w| w == b"bento_"));
    if !dirty {
        return;
    }
    let kept: Vec<_> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| {
            let kept: Vec<_> = v
                .to_str()
                .ok()?
                .split(';')
                .map(str::trim)
                .filter(|p| !p.starts_with("bento_"))
                .collect();
            HeaderValue::from_str(&kept.join("; ")).ok().filter(|v| !v.is_empty())
        })
        .collect();
    headers.remove(header::COOKIE);
    for v in kept {
        headers.append(header::COOKIE, v);
    }
}

fn upgrade_of(headers: &HeaderMap) -> Option<HeaderValue> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
        .then(|| headers.get(header::UPGRADE).cloned())
        .flatten()
}

fn clean(headers: &mut HeaderMap, upgrade: Option<&HeaderValue>) {
    let extra: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|t| t.split(','))
        .map(str::trim)
        .filter(|t| !t.is_empty() && !HOP_BY_HOP.iter().any(|h| h.as_str().eq_ignore_ascii_case(t)))
        .filter_map(|t| HeaderName::from_bytes(t.as_bytes()).ok())
        .collect();
    for name in extra {
        headers.remove(name);
    }
    for name in &HOP_BY_HOP {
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
        let mut h = HeaderMap::new();
        for &(k, v) in pairs {
            h.append(k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn a_vm_never_sees_bento_cookies() {
        let mut sent =
            headers(&[("cookie", "a=1; bento_session=secret; b=2"), ("cookie", "bento_login=x")]);
        strip_credentials(&mut sent);
        assert_eq!(sent.get_all("cookie").iter().collect::<Vec<_>>(), ["a=1; b=2"]);
        let mut clean_cookies = headers(&[("cookie", "a=1; b=2")]);
        strip_credentials(&mut clean_cookies);
        assert_eq!(clean_cookies.get_all("cookie").iter().collect::<Vec<_>>(), ["a=1; b=2"]);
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
        let req = || {
            let mut r = Request::new(Body::empty());
            *r.headers_mut() = headers(&[
                ("x-forwarded-for", "9.9.9.9"),
                ("x-forwarded-proto", "https"),
                ("forwarded", "x"),
            ]);
            r
        };
        let near = forwarded(req(), "a.example", "127.0.0.1".parse().unwrap());
        assert_eq!(near.headers()["x-forwarded-for"], "9.9.9.9, 127.0.0.1");
        assert_eq!(near.headers()["x-forwarded-proto"], "https");
        let far = forwarded(req(), "a.example", "192.168.1.5".parse().unwrap());
        assert_eq!(far.headers()["x-forwarded-for"], "192.168.1.5");
        assert_eq!(far.headers()["x-forwarded-proto"], "http");
        assert_eq!(far.headers()["x-forwarded-host"], "a.example");
        assert!(!far.headers().contains_key("forwarded"));
    }
}
