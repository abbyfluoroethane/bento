//! The dashboard: a single-page app, pre-compressed and embedded in the binary.

use std::io::Read;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use flate2::read::GzDecoder;

include!(concat!(env!("OUT_DIR"), "/dashboard_assets.rs"));

pub fn router() -> Router {
    Router::new().fallback(axum::routing::get(file))
}

async fn file(uri: Uri, headers: HeaderMap) -> Response {
    let path = match uri.path().trim_start_matches('/') {
        "favicon.ico" => "assets/branding/favicon.png",
        path => path,
    };
    // Every page of the app is index.html, and the app reads the path.
    let is_page = path.rsplit('/').next().is_none_or(|name| !name.contains('.'));
    let path = if is_page { "index.html" } else { path };
    let Some(asset) = lookup(path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let etag = HeaderValue::from_static(asset.etag);
    let cache = HeaderValue::from_static(asset.cache);
    if headers.get(header::IF_NONE_MATCH).is_some_and(|known| known.as_bytes() == etag.as_bytes()) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag), (header::CACHE_CONTROL, cache)])
            .into_response();
    }
    let accepts_gzip =
        headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).is_some_and(|s| {
            s.split(',')
                .any(|p| p.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("gzip"))
        });

    let mut resp = if asset.gzip && accepts_gzip {
        Response::new(Body::from(Bytes::from_static(asset.body)))
    } else if asset.gzip {
        let mut raw = Vec::with_capacity(asset.body.len() * 3);
        if GzDecoder::new(asset.body).read_to_end(&mut raw).is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Response::new(Body::from(raw))
    } else {
        Response::new(Body::from(Bytes::from_static(asset.body)))
    };

    let h = resp.headers_mut();
    h.insert(header::ETAG, etag);
    h.insert(header::CACHE_CONTROL, cache);
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(asset.content_type));
    if asset.gzip {
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        if accepts_gzip {
            h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
    }
    resp
}
