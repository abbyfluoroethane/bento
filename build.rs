//! Fails early, with advice, when the dashboard has not been built.

fn main() {
    println!("cargo:rerun-if-changed=web/build");
    if !std::path::Path::new("web/build/index.html").exists() {
        panic!("the dashboard is not built: run `make dashboard` (it needs Node and npm)");
    }
}
