//! The web app built into the server binary (see `build.rs`), so an installed
//! `safelight` needs no folder beside it. `--web-dir` still takes precedence.

use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};

#[cfg(embedded_web)]
static WEB: include_dir::Dir<'static> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/../safelight-web/dist");

/// Whether this build carries the web app.
pub fn available() -> bool {
    cfg!(embedded_web)
}

#[cfg(embedded_web)]
fn file(path: &str) -> Option<&'static [u8]> {
    WEB.get_file(path).map(|f| f.contents())
}

#[cfg(not(embedded_web))]
fn file(_: &str) -> Option<&'static [u8]> {
    None
}

/// A file of the app, or the page itself for any other path (the app routes in the
/// browser).
pub async fn serve(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let (path, bytes) = match file(path).filter(|_| !path.is_empty()) {
        Some(b) => (path, b),
        None => match file("index.html") {
            Some(b) => ("index.html", b),
            None => return (StatusCode::NOT_FOUND, "no web app").into_response(),
        },
    };
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    // Trunk's outputs carry a content hash: they never change.
    let hashed = path
        .rsplit('-')
        .next()
        .is_some_and(|tail| tail.len() > 16 && tail[..16].bytes().all(|b| b.is_ascii_hexdigit()));
    let cache = if hashed {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let mut res = bytes.into_response();
    let headers = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(mime.as_ref()) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    res
}
