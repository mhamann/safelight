//! Editing proxies over HTTP: built on demand, cached by content, revalidated by ETag,
//! never gzipped again, and evicted least-recently-used beyond the cache cap.

mod common;

use common::*;
use safelight_pipeline::proxy;

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn proxies_are_built_cached_and_evicted() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("Pictures");
    write_jpeg(&lib.join("a.jpg"), 10);
    write_jpeg(&lib.join("b.jpg"), 200);
    let catalog = tmp.path().join("catalog.sqlite");
    let mut cat = safelight_catalog::Catalog::open(&catalog).unwrap();
    cat.scan(&lib, &Default::default(), &mut |_| {}).unwrap();
    let ids: Vec<_> = cat
        .grid(&Default::default())
        .unwrap()
        .iter()
        .map(|i| i.id)
        .collect();
    add_user(&catalog, "matt", "correct horse battery");
    // Room for one tiny proxy only.
    let addr = start_with(&catalog, |s| s.set_proxy_cache_bytes(1)).await;
    let cookie = cookie(&login(addr, "matt", "correct horse battery").await);
    let auth = [("Cookie", cookie.as_str()), ("Accept-Encoding", "gzip")];

    let (status, head, body) = get_raw(addr, &format!("/proxy/{}", ids[0]), &auth).await;
    assert_eq!(status, 200, "{head}");
    assert_eq!(header(&head, "content-type"), Some(proxy_content_type()));
    assert_eq!(
        header(&head, "content-encoding"),
        None,
        "already compressed"
    );
    let scene = proxy::decode(&body).expect("valid proxy");
    assert_eq!((scene.width, scene.height), (96, 64));
    assert!(scene.color.display_referred, "JPEG source");

    // Revalidation is cheap and exact.
    let etag = header(&head, "etag").unwrap().to_owned();
    let (status, _, body) = get_raw(
        addr,
        &format!("/proxy/{}", ids[0]),
        &[("Cookie", &cookie), ("If-None-Match", &etag)],
    )
    .await;
    assert_eq!((status, body.len()), (304, 0));

    // A second photo pushes the first out of the (tiny) cache.
    let dir = safelight_server::proxies_dir(&catalog);
    let (status, _, _) = get_raw(addr, &format!("/proxy/{}", ids[1]), &auth).await;
    assert_eq!(status, 200);
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(files.len(), 1, "LRU keeps only the newest within the cap");
    // ...and it is rebuilt on demand.
    let (status, _, again) = get_raw(addr, &format!("/proxy/{}", ids[0]), &auth).await;
    assert_eq!(status, 200);
    assert_eq!(proxy::decode(&again).unwrap().width, 96);

    assert_eq!(
        get_raw(addr, &format!("/proxy/{}", ids[0]), &[]).await.0,
        401
    );
    assert_eq!(
        get_raw(addr, "/proxy/999999", &[("Cookie", &cookie)])
            .await
            .0,
        404
    );
}

fn proxy_content_type() -> &'static str {
    "application/x-safelight-proxy"
}
