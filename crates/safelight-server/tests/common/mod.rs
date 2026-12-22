//! Helpers shared by the server integration tests.
#![allow(dead_code)]

use std::io::Cursor;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use safelight_catalog::Catalog;
use safelight_protocol::{ClientMessage, Event, Request, Response, ServerMessage, decode, encode};
use safelight_server::{AppState, router};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

pub type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub fn write_jpeg(path: &Path, seed: u8) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let img = image::RgbImage::from_fn(96, 64, |x, y| image::Rgb([seed, x as u8, y as u8]));
    let mut buf = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Jpeg)
        .unwrap();
    std::fs::write(path, buf).unwrap();
}

/// Serve `catalog` on a random loopback port, as `safelight serve` would.
pub async fn start(catalog: &Path) -> SocketAddr {
    start_with(catalog, |_| {}).await
}

/// [`start`], adjusting the server state first.
pub async fn start_with(catalog: &Path, configure: impl FnOnce(&AppState)) -> SocketAddr {
    let state = AppState::open(catalog, 2).unwrap();
    configure(&state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state, None).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(axum::serve(listener, app).into_future());
    addr
}

pub fn add_user(catalog: &Path, username: &str, password: &str) {
    let hash = safelight_server::auth::hash_password(password).unwrap();
    Catalog::open(catalog)
        .unwrap()
        .create_user(username, &hash)
        .unwrap();
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: String,
    pub body: String,
}

impl HttpResponse {
    /// The session token from a `Set-Cookie` header, if any.
    pub fn session_cookie(&self) -> Option<String> {
        self.headers
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
            .find_map(|l| {
                l.split_once("safelight_session=")
                    .map(|(_, v)| v.split(';').next().unwrap().to_owned())
            })
    }

    pub fn header(&self, name: &str) -> Option<String> {
        let prefix = format!("{}:", name.to_ascii_lowercase());
        self.headers
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with(&prefix))
            .map(|l| l[prefix.len()..].trim().to_owned())
    }
}

/// GET returning status, raw header block and the exact body bytes.
pub async fn get_raw(
    addr: SocketAddr,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> (u16, String, Vec<u8>) {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).into_owned();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head, out[split + 4..].to_vec())
}

/// Minimal HTTP/1.1 client: enough to inspect status, headers and cookies exactly.
pub async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> HttpResponse {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    HttpResponse {
        status,
        headers: head.to_owned(),
        body: body.to_owned(),
    }
}

pub fn creds(username: &str, password: &str) -> String {
    format!(r#"{{"username":"{username}","password":"{password}"}}"#)
}

/// Log in and return the session token.
pub async fn login(addr: SocketAddr, username: &str, password: &str) -> String {
    let res = http(addr, "POST", "/auth/login", &[], &creds(username, password)).await;
    assert_eq!(res.status, 200, "login failed: {}", res.body);
    res.session_cookie().expect("login sets a session cookie")
}

pub fn cookie(token: &str) -> String {
    format!("safelight_session={token}")
}

pub async fn try_connect(
    addr: SocketAddr,
    token: Option<&str>,
    origin: Option<&str>,
) -> Result<Ws, u16> {
    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    if let Some(t) = token {
        req.headers_mut()
            .insert("Cookie", cookie(t).parse().unwrap());
    }
    if let Some(o) = origin {
        req.headers_mut().insert("Origin", o.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(res)) => Err(res.status().as_u16()),
        Err(e) => panic!("unexpected websocket error: {e}"),
    }
}

pub async fn connect(addr: SocketAddr, token: &str) -> Ws {
    try_connect(addr, Some(token), None)
        .await
        .expect("websocket connect")
}

pub async fn send(ws: &mut Ws, id: u32, request: Request) {
    ws.send(Message::Binary(
        encode(&ClientMessage { id, request }).into(),
    ))
    .await
    .unwrap();
}

/// Next decoded server message, or `None` if the socket closed.
pub async fn next_or_close(ws: &mut Ws) -> Option<ServerMessage> {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("timed out")?;
        match msg {
            Ok(Message::Binary(bytes)) => return Some(decode(&bytes).unwrap()),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

pub async fn next(ws: &mut Ws) -> ServerMessage {
    next_or_close(ws).await.expect("socket closed")
}

/// Next response with `id`, skipping events.
pub async fn response(ws: &mut Ws, id: u32) -> Response {
    loop {
        if let ServerMessage::Response { id: got, body } = next(ws).await {
            assert_eq!(got, id);
            return body.expect("request failed");
        }
    }
}

pub async fn event(ws: &mut Ws, matches: impl Fn(&Event) -> bool) -> Event {
    loop {
        if let ServerMessage::Event(e) = next(ws).await
            && matches(&e)
        {
            return e;
        }
    }
}
