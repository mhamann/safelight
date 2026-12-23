//! Folder watching: a photo copied into the library appears without a rescan.

mod common;

use common::*;

#[tokio::test(flavor = "multi_thread")]
async fn new_photos_appear_on_their_own() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("Pictures");
    write_jpeg(&lib.join("a.jpg"), 1);
    let catalog = tmp.path().join("catalog.sqlite");
    safelight_catalog::Catalog::open(&catalog)
        .unwrap()
        .scan(&lib, &Default::default(), &mut |_| {})
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = safelight_server::ServerConfig {
        catalog: catalog.clone(),
        addr: listener.local_addr().unwrap(),
        web_dir: None,
        readers: 1,
        scan_on_start: false,
        secure_cookies: false,
        proxy_cache_bytes: 1 << 20,
        local_token: None,
        watch: true,
        write_xmp: false,
    };
    tokio::spawn(safelight_server::serve_on(
        config,
        listener,
        std::future::pending(),
    ));
    // (The watcher starts up, then a new photo lands in a new folder.)
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    write_jpeg(&lib.join("2026/new.jpg"), 2);
    let photos = || {
        safelight_catalog::Catalog::open(&catalog)
            .unwrap()
            .stats()
            .unwrap()
            .photos
    };
    // (If the watcher wasn't registered yet, the next photo is seen.)
    let started = std::time::Instant::now();
    let mut seed = 3u8;
    let mut last_write = std::time::Instant::now();
    while photos() < 2 {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(40),
            "new photos didn't appear"
        );
        if last_write.elapsed() > std::time::Duration::from_secs(8) {
            write_jpeg(&lib.join(format!("2026/new{seed}.jpg")), seed);
            seed += 1;
            last_write = std::time::Instant::now();
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}
