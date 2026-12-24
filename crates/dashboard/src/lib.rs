//! The dashboard: a Svelte single-page app, built from `web/` into
//! `web/build` by `make dashboard` and embedded here at compile time. The
//! deployed artifact stays one binary with no Node runtime.
//!
//! The router answers every path the API does not. A file in the build is
//! served as itself; any other path whose last segment has no dot is a
//! client route and gets `index.html`. The sign-in gate in `bentod` sits in
//! front and skips paths that look like files, so anyone can fetch the
//! built files; none carries session meaning.

use std::borrow::Cow;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rust_embed::RustEmbed;

/// The built app. `build.rs` stops the compile with advice when it is
/// missing.
#[derive(RustEmbed)]
#[folder = "web/build"]
struct Dist;

/// A source of asset bytes. Tests substitute an in-memory map so the routing
/// rules run without the embedded tree.
pub trait Assets: Send + Sync + 'static {
    /// The bytes of `path`, or `None` when no such file exists.
    fn get(&self, path: &str) -> Option<Cow<'static, [u8]>>;
}

/// The asset tree embedded in this binary.
#[derive(Clone, Copy, Default)]
pub struct Embedded;

impl Assets for Embedded {
    fn get(&self, path: &str) -> Option<Cow<'static, [u8]>> {
        Dist::get(path).map(|file| file.data)
    }
}

/// Browsers ask for `/favicon.ico` whatever the link tags say.
const FAVICON: &str = "assets/branding/favicon.png";

/// The page every client route loads.
const INDEX: &str = "index.html";

/// SvelteKit puts content-hashed files here. A new build gets new names, so
/// a browser may keep these for good.
const IMMUTABLE: &str = "_app/immutable/";

/// Serves the embedded app.
pub fn router() -> Router {
    router_from(Embedded)
}

/// Serves an app from any [`Assets`]. A hashed file under [`IMMUTABLE`] is
/// cached for a year. Every other answer carries an entity tag over its bytes
/// and is revalidated on every load: a new deploy takes effect at once, and
/// an unchanged file costs one small round trip.
pub fn router_from(assets: impl Assets) -> Router {
    let assets = Arc::new(assets);
    let for_icon = Arc::clone(&assets);
    Router::new()
        .route(
            "/favicon.ico",
            get(move |request: Request<Body>| async move {
                respond(for_icon.as_ref(), &request, Some(FAVICON.to_owned()))
            }),
        )
        .fallback(move |request: Request<Body>| async move {
            let path = asset_path(request.uri()).and_then(|path| {
                if assets.get(&path).is_some() {
                    Some(path)
                } else if is_client_route(&path) {
                    Some(INDEX.to_owned())
                } else {
                    None
                }
            });
            respond(assets.as_ref(), &request, path)
        })
}

/// A path the app routes itself, such as `vm/{uuid}/settings`: the last
/// segment has no dot, and it is not under `/api/`, whose unknown paths
/// answer JSON 404 from the API router. The root is the home page.
fn is_client_route(path: &str) -> bool {
    !path.starts_with("api/")
        && path != "api"
        && path
            .rsplit('/')
            .next()
            .is_none_or(|last| !last.contains('.'))
}

/// The file path a request names: the leading slash removed and `.` and
/// `..` segments resolved, so nothing escapes the tree. The root is
/// `index.html`.
fn asset_path(uri: &Uri) -> Option<String> {
    let rest = uri.path().strip_prefix('/')?;
    let mut parts: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    Some(if parts.is_empty() {
        INDEX.to_owned()
    } else {
        parts.join("/")
    })
}

fn respond(assets: &dyn Assets, request: &Request<Body>, path: Option<String>) -> Response {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response();
    }
    let Some(path) = path else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let Some(body) = assets.get(&path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let tag = etag(&body);
    let no_cache = (
        header::CACHE_CONTROL,
        HeaderValue::from_static(if path.starts_with(IMMUTABLE) {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        }),
    );
    if request
        .headers()
        .get(header::IF_NONE_MATCH)
        .is_some_and(|value| value == tag)
    {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, tag), no_cache]).into_response();
    }
    let content_type = mime_guess::from_path(&path).first_or_octet_stream();
    let content_type = HeaderValue::from_str(content_type.as_ref())
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            no_cache,
            (header::ETAG, tag),
        ],
        body.into_owned(),
    )
        .into_response()
}

/// A weak entity tag over the bytes: FNV-1a, enough to tell deploys apart.
fn etag(bytes: &[u8]) -> HeaderValue {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    HeaderValue::from_str(&format!("W/\"{hash:016x}\"")).expect("hex is a valid header")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::HeaderMap;
    use std::collections::HashMap;
    use tower::ServiceExt;

    struct Fake(HashMap<String, Cow<'static, [u8]>>);

    impl Assets for Fake {
        fn get(&self, path: &str) -> Option<Cow<'static, [u8]>> {
            self.0.get(path).cloned()
        }
    }

    fn app() -> Router {
        let files = [
            ("index.html", "<app>"),
            ("_app/immutable/entry/start.abc123.js", "start()"),
            ("_app/version.json", "{}"),
            ("assets/fonts/plex.woff2", "font"),
            ("assets/branding/favicon.png", "<png>"),
        ];
        router_from(Fake(
            files
                .iter()
                .map(|(p, b)| ((*p).to_owned(), Cow::Owned(b.as_bytes().to_vec())))
                .collect(),
        ))
    }

    async fn get(path: &str, if_none_match: Option<&str>) -> (StatusCode, HeaderMap, String) {
        let mut builder = Request::builder().uri(path);
        if let Some(tag) = if_none_match {
            builder = builder.header(header::IF_NONE_MATCH, tag);
        }
        let res = app()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn every_client_route_loads_the_app() {
        for path in [
            "/",
            "/new",
            "/vm/00000000-0000-0000-0000-0000017b573f",
            "/vm/00000000-0000-0000-0000-0000017b573f/settings",
            "/settings/account",
            "/authorize-app",
        ] {
            let (status, headers, body) = get(path, None).await;
            assert_eq!((status, body.as_str()), (StatusCode::OK, "<app>"), "{path}");
            assert!(
                headers[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with("text/html")
            );
            // A deploy must reach an open tab on its next load.
            assert_eq!(headers[header::CACHE_CONTROL], "no-cache", "{path}");
        }
    }

    #[tokio::test]
    async fn hashed_files_are_immutable_and_others_revalidate() {
        let (status, headers, body) = get("/_app/immutable/entry/start.abc123.js", None).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "start()"));
        assert!(
            headers[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("immutable")
        );
        let (_, headers, _) = get("/_app/version.json", None).await;
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert!(headers[header::ETAG].to_str().unwrap().starts_with("W/\""));
    }

    #[tokio::test]
    async fn revalidation_answers_304() {
        let (_, headers, _) = get("/assets/fonts/plex.woff2", None).await;
        let tag = headers[header::ETAG].to_str().unwrap().to_string();
        let (status, _, body) = get("/assets/fonts/plex.woff2", Some(&tag)).await;
        assert_eq!((status, body.as_str()), (StatusCode::NOT_MODIFIED, ""));
        let (status, _, _) = get("/assets/fonts/plex.woff2", Some("W/\"stale\"")).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_missing_file_and_an_api_path_are_404() {
        for path in [
            "/assets/missing.js",
            "/_app/immutable/gone.js",
            "/api",
            "/api/nope",
            // `..` cannot climb out to a file beside the tree.
            "/../Cargo.toml",
        ] {
            let (status, _, body) = get(path, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert_ne!(body, "<app>", "{path}");
        }
        // `..` cannot climb above the tree: this resolves inside it.
        assert_eq!(
            get("/assets/branding/../fonts/plex.woff2", None).await.0,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn favicon_ico_is_the_png() {
        let (status, headers, body) = get("/favicon.ico", None).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "<png>"));
        assert!(
            headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("image/png")
        );
    }

    #[tokio::test]
    async fn only_get_and_head() {
        let res = app()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/new")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[test]
    fn the_embedded_build_has_the_app_and_the_sign_in_assets() {
        // The sign-in page in bento-auth links the fonts and the branding
        // by these paths.
        for path in [
            "index.html",
            "assets/fonts/ibm-plex-sans-latin-400-normal.woff2",
            "assets/fonts/ibm-plex-sans-latin-500-normal.woff2",
            "assets/fonts/ibm-plex-mono-latin-600-normal.woff2",
            "assets/branding/favicon.svg",
            "assets/branding/favicon.png",
            "assets/branding/wordmark.png",
        ] {
            assert!(Embedded.get(path).is_some(), "missing {path}");
        }
        assert!(
            Dist::iter().any(|path| path.starts_with(IMMUTABLE)),
            "no built scripts"
        );
    }
}
