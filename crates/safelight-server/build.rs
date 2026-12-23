//! Builds the web app into the server when it has been built (`trunk build` in
//! `crates/safelight-web`): `cfg(embedded_web)`. Set `SAFELIGHT_NO_EMBED=1` to leave
//! it out.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(embedded_web)");
    println!("cargo::rerun-if-changed=../safelight-web/dist");
    println!("cargo::rerun-if-env-changed=SAFELIGHT_NO_EMBED");
    let dist = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("../safelight-web/dist");
    if dist.join("index.html").is_file() && std::env::var_os("SAFELIGHT_NO_EMBED").is_none() {
        println!("cargo::rustc-cfg=embedded_web");
    }
}
