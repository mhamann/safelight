//! Boots a real server on a random port and talks to it like the web app does.

mod common;

use common::*;
use safelight_catalog::Catalog;
use safelight_core::{Flag, PhotoFilter};
use safelight_protocol::{Event, PROTOCOL_VERSION, Request, Response, ServerMessage};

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

    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let auth = cookie(&token);

    let mut a = connect(addr, &token).await;
    let mut b = connect(addr, &token).await;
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
    let with_cookie = [("Cookie", auth.as_str())];
    let res = http(
        addr,
        "GET",
        &format!("/preview/{id}/2048?r=1"),
        &with_cookie,
        "",
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type").as_deref(), Some("image/jpeg"));
    assert_eq!(
        res.header("cache-control").as_deref(),
        Some("private, max-age=31536000, immutable")
    );
    assert_eq!(
        http(addr, "GET", "/preview/999999/512", &with_cookie, "")
            .await
            .status,
        404
    );
    assert_eq!(
        http(addr, "GET", &format!("/preview/{id}/77"), &with_cookie, "")
            .await
            .status,
        404
    );

    // Export downloads a finished image; requires sign-in.
    let dl = http(
        addr,
        "GET",
        &format!("/export/{id}?size=48"),
        &with_cookie,
        "",
    )
    .await;
    assert_eq!(dl.status, 200);
    assert_eq!(dl.header("content-type").as_deref(), Some("image/jpeg"));
    assert!(
        dl.header("content-disposition")
            .unwrap()
            .contains("attachment; filename=\"a.jpg\"")
    );
    assert_eq!(
        http(addr, "GET", &format!("/export/{id}"), &[], "")
            .await
            .status,
        401
    );
    assert_eq!(
        http(addr, "GET", "/export/999999", &with_cookie, "")
            .await
            .status,
        404
    );
    assert_eq!(
        http(
            addr,
            "GET",
            &format!("/export/{id}?format=gif"),
            &with_cookie,
            ""
        )
        .await
        .status,
        400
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
