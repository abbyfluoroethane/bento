//! Stops the compile with advice when the dashboard has not been built.
//! `rust-embed` would otherwise fail with a bare "folder not found", or, in
//! a debug build, start with an empty dashboard (SPEC 17.1).

fn main() {
    println!("cargo:rerun-if-changed=web/build/index.html");
    if !std::path::Path::new("web/build/index.html").exists() {
        panic!(
            "the dashboard is not built: run `make dashboard` (it needs Node and npm) \
             before building bentod"
        );
    }
}
