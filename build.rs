//! Pre-compresses the built dashboard into `OUT_DIR` and generates a static lookup table.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;

fn main() {
    let root = Path::new("web/build");
    println!("cargo:rerun-if-changed=web/build");
    if !root.join("index.html").exists() {
        panic!("the dashboard is not built: run `make dashboard` (it needs Node and npm)");
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let gz_dir = out_dir.join("dashboard_gz");
    let _ = fs::remove_dir_all(&gz_dir);
    fs::create_dir_all(&gz_dir).unwrap();

    let mut files = Vec::new();
    collect(root, root, &mut files);
    files.sort();

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let mut code = String::from(
        "struct Asset { body: &'static [u8], gzip: bool, content_type: &'static str, etag: &'static str, cache: &'static str }\n\
         fn lookup(path: &str) -> Option<Asset> {\n\
         match path {\n",
    );

    for (idx, rel) in files.iter().enumerate() {
        let abs = manifest.join(root).join(rel);
        println!("cargo:rerun-if-changed={}", root.join(rel).display());
        let raw = fs::read(&abs).unwrap();
        let etag = format!("\"\\\"{}\\\"\"", hash128_hex(&raw));
        let content_type = mime_type(rel);
        let cache = if rel.starts_with("_app/immutable/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };

        let (include_path, gzip) = if should_compress(rel) {
            let mut enc = GzEncoder::new(Vec::new(), Compression::best());
            enc.write_all(&raw).unwrap();
            let compressed = enc.finish().unwrap();
            if compressed.len() + 32 < raw.len() {
                let dst = gz_dir.join(format!("{idx}.gz"));
                fs::write(&dst, &compressed).unwrap();
                (dst, true)
            } else {
                (abs, false)
            }
        } else {
            (abs, false)
        };

        code.push_str(&format!(
            "  {rel:?} => Some(Asset {{ body: include_bytes!({:?}), gzip: {gzip}, content_type: {content_type:?}, etag: {etag}, cache: {cache:?} }}),\n",
            include_path.to_str().unwrap(),
        ));
    }

    code.push_str("  _ => None,\n}\n}\n");
    fs::write(out_dir.join("dashboard_assets.rs"), code).unwrap();
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(root, &path, out);
        } else if path.is_file() {
            let rel = path.strip_prefix(root).unwrap().to_str().unwrap().replace('\\', "/");
            out.push(rel);
        }
    }
}

fn should_compress(path: &str) -> bool {
    matches!(
        path.rsplit('.').next().unwrap_or(""),
        "html" | "js" | "mjs" | "css" | "svg" | "json" | "wasm" | "txt" | "xml"
    )
}

fn mime_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Deterministic 128-bit FNV-1a pair for content ETags without extra build-deps.
fn hash128_hex(data: &[u8]) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in data {
        h1 = (h1 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        h2 = (h2 ^ u64::from(b).rotate_left(3)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    format!("{h1:016x}{h2:016x}")
}
