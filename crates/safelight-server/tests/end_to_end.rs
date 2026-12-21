//! Boots a real server on a random port and talks to it like the web app does.

use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use safelight_catalog::Catalog;
use safelight_core::{Flag, PhotoFilter};
use safelight_protocol::{
    ClientMessage, Event, PROTOCOL_VERSION, Request, Response, ServerMessage, decode, encode,
};
use safelight_server::{AppState, router};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn write_jpeg(path: &Path, seed: u8) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let img = image::RgbImage::from_fn(96, 64, |x, y| image::Rgb([seed, x as u8, y as u8]));
    let mut buf = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Jpeg)
        .unwrap();
    std::fs::write(path, buf).unwrap();
}

async fn connect(addr: std::net::SocketAddr) -> Ws {
    tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap()
        .0
}

async fn send(ws: &mut Ws, id: u32, request: Request) {
    ws.send(Message::Binary(
        encode(&ClientMessage { id, request }).into(),
    ))
    .await
    .unwrap();
}

async fn next(ws: &mut Ws) -> ServerMessage {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("timed out")
            .unwrap()
            .unwrap();
        if let Message::Binary(bytes) = msg {
            return decode(&bytes).unwrap();
        }
    }
}

/// Next response with `id`, skipping events.
async fn response(ws: &mut Ws, id: u32) -> Response {
    loop {
        if let ServerMessage::Response { id: got, body } = next(ws).await {
            assert_eq!(got, id);
            return body.expect("request failed");
        }
    }
}

async fn event(ws: &mut Ws, matches: impl Fn(&Event) -> bool) -> Event {
    loop {
        if let ServerMessage::Event(e) = next(ws).await
            && matches(&e)
        {
            return e;
        }
    }
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn browse_edit_and_live_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("Pictures");
    write_jpeg(&lib.join("2025/a.jpg"), 1);
    write_jpeg(&lib.join("2025/b.jpg"), 2);
    let catalog = tmp.path().join("catalog.sqlite");
    Catalog::open(&catalog)
        .unwrap()
        .scan(&lib, &Default::default(), &mut |_| {})
        .unwrap();

    let state = AppState::open(&catalog, 2).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router(state, None)).into_future());

    let mut a = connect(addr).await;
    let mut b = connect(addr).await;
    send(
        &mut a,
        1,
        Request::Hello {
            protocol: PROTOCOL_VERSION,
        },
    )
    .await;
    assert!(matches!(
        response(&mut a, 1).await,
        Response::Welcome { .. }
    ));

    send(
        &mut a,
        2,
        Request::Hello {
            protocol: PROTOCOL_VERSION + 1,
        },
    )
    .await;
    match next(&mut a).await {
        ServerMessage::Response {
            id: 2,
            body: Err(e),
        } => assert!(e.contains("protocol mismatch")),
        other => panic!("expected mismatch error, got {other:?}"),
    }

    send(
        &mut a,
        3,
        Request::Grid {
            filter: PhotoFilter::default(),
        },
    )
    .await;
    let Response::Grid { items } = response(&mut a, 3).await else {
        panic!()
    };
    assert_eq!(items.len(), 2);
    let id = items[0].id;
    assert_eq!((items[0].width, items[0].height), (96, 64));
    assert!(items[0].preview_rev >= 1);

    // An edit on client A shows up on client B as an event.
    send(
        &mut a,
        4,
        Request::SetRating {
            ids: vec![id],
            rating: 5,
        },
    )
    .await;
    assert_eq!(response(&mut a, 4).await, Response::Changed { count: 1 });
    let Event::PhotosChanged(changed) =
        event(&mut b, |e| matches!(e, Event::PhotosChanged(_))).await
    else {
        unreachable!()
    };
    assert_eq!((changed[0].id, changed[0].rating), (id, 5));

    send(
        &mut b,
        5,
        Request::SetFlag {
            ids: vec![id],
            flag: Flag::Pick,
        },
    )
    .await;
    response(&mut b, 5).await;
    send(
        &mut b,
        6,
        Request::Tag {
            ids: vec![id],
            keyword: "Holidays/Christmas".into(),
        },
    )
    .await;
    response(&mut b, 6).await;
    event(&mut a, |e| *e == Event::LibraryChanged).await;

    send(&mut a, 7, Request::Sidebar).await;
    let Response::Sidebar(sidebar) = response(&mut a, 7).await else {
        panic!()
    };
    assert_eq!((sidebar.total, sidebar.picks), (2, 1));
    assert_eq!(
        sidebar
            .keywords
            .iter()
            .map(|k| k.path.as_str())
            .collect::<Vec<_>>(),
        ["Holidays", "Holidays/Christmas"]
    );
    assert_eq!(
        sidebar.folders.iter().map(|f| f.photo_count).sum::<u64>(),
        2
    );

    send(&mut a, 8, Request::Photo { id }).await;
    let Response::Photo(detail) = response(&mut a, 8).await else {
        panic!()
    };
    assert_eq!(detail.keywords, ["Holidays/Christmas"]);

    // Previews are plain HTTP with immutable caching on versioned URLs.
    let res = http_get(addr, &format!("/preview/{id}/2048?r=1")).await;
    assert!(res.starts_with("HTTP/1.1 200"), "{res:.200}");
    assert!(res.to_lowercase().contains("content-type: image/jpeg"));
    assert!(res.contains("immutable"));
    assert!(
        http_get(addr, "/preview/999999/512")
            .await
            .starts_with("HTTP/1.1 404")
    );
    assert!(
        http_get(addr, &format!("/preview/{id}/77"))
            .await
            .starts_with("HTTP/1.1 404")
    );

    // Background rescan reports progress and completion to everyone.
    write_jpeg(&lib.join("2026/c.jpg"), 3);
    send(&mut a, 9, Request::Rescan).await;
    assert_eq!(response(&mut a, 9).await, Response::ScanStarted);
    let finished = event(&mut b, |e| matches!(e, Event::ScanFinished { .. })).await;
    assert!(
        matches!(finished, Event::ScanFinished { added: 1, .. }),
        "{finished:?}"
    );
}
