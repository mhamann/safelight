//! Edits made by another program (the MCP server, the CLI) reach connected clients.

mod common;

use std::time::Duration;

use common::*;
use safelight_protocol::Event;

#[tokio::test(flavor = "multi_thread")]
async fn outside_edits_are_pushed_live() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("Pictures");
    write_jpeg(&lib.join("a.jpg"), 1);
    let catalog = tmp.path().join("catalog.sqlite");
    safelight_catalog::Catalog::open(&catalog)
        .unwrap()
        .scan(&lib, &Default::default(), &mut |_| {})
        .unwrap();
    add_user(&catalog, "matt", "correct horse battery");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = safelight_server::ServerConfig {
        catalog: catalog.clone(),
        addr,
        web_dir: None,
        readers: 1,
        scan_on_start: false,
        secure_cookies: false,
        proxy_cache_bytes: 1 << 20,
        local_token: None,
        watch: false,
        write_xmp: false,
    };
    tokio::spawn(safelight_server::serve_on(
        config,
        listener,
        std::future::pending(),
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &token).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Another program rates the photo...
    let mut other = safelight_catalog::Catalog::open(&catalog).unwrap();
    let id = other.query(&Default::default()).unwrap()[0].id;
    other.set_rating(&[id], 4).unwrap();
    let rated = tokio::time::timeout(
        Duration::from_secs(10),
        event(&mut ws, |e| matches!(e, Event::PhotosChanged(items) if items.iter().any(|i| i.id == id && i.rating == 4))),
    )
    .await;
    assert!(rated.is_ok(), "the rating reached the client");
    // ...and tags it: the library's structure changed.
    let kw = other.ensure_keyword("Places/Home").unwrap();
    other.tag(&[id], kw).unwrap();
    let changed = tokio::time::timeout(
        Duration::from_secs(10),
        event(&mut ws, |e| *e == Event::LibraryChanged),
    )
    .await;
    assert!(changed.is_ok(), "the new keyword reached the client");
}
