//! The dashboard: a single-page app, embedded in the binary.

use axum::Router;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

use crate::types::hex;

#[derive(RustEmbed)]
#[folder = "web/build"]
struct Files;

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
    let Some(file) = Files::get(path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let tag = format!("\"{}\"", hex(&file.metadata.sha256_hash()[..16]));
    // The build puts a hash in these names.
    let immutable = path.starts_with("_app/immutable/");
    let cache = if immutable { "public, max-age=31536000, immutable" } else { "no-cache" };
    let caching = [(header::ETAG, tag.clone()), (header::CACHE_CONTROL, cache.to_owned())];
    if headers.get(header::IF_NONE_MATCH).is_some_and(|known| known.as_bytes() == tag.as_bytes()) {
        return (StatusCode::NOT_MODIFIED, caching).into_response();
    }
    let kind = mime_guess::from_path(path).first_or_octet_stream();
    (caching, [(header::CONTENT_TYPE, kind.to_string())], file.data).into_response()
}
