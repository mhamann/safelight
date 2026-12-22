//! Editing over the API: read an edit, render live with arbitrary settings, save it.

mod common;

use common::*;
use safelight_protocol::{DevelopSettings, Event, Request, Response, ServerMessage, render_url};

fn mean_brightness(jpeg: &[u8]) -> f64 {
    let img = image::load_from_memory(jpeg).unwrap().to_rgb8();
    img.as_raw().iter().map(|v| *v as f64).sum::<f64>() / img.as_raw().len() as f64
}

async fn get_bytes(addr: std::net::SocketAddr, path: &str, cookie: &str) -> (u16, Vec<u8>) {
    let res = http(addr, "GET", path, &[("Cookie", cookie)], "").await;
    // The minimal client returns the body as lossy text; re-fetch raw bytes for images.
    if res.status != 200 {
        return (res.status, Vec::new());
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    (200, out[split..].to_vec())
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_render_and_save() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("Pictures");
    write_jpeg(&lib.join("a.jpg"), 90);
    let catalog = tmp.path().join("catalog.sqlite");
    safelight_catalog::Catalog::open(&catalog)
        .unwrap()
        .scan(&lib, &Default::default(), &mut |_| {})
        .unwrap();
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let cookie = cookie(&token);
    let mut ws = connect(addr, &token).await;

    send(
        &mut ws,
        1,
        Request::Grid {
            filter: Default::default(),
        },
    )
    .await;
    let Response::Grid { items } = response(&mut ws, 1).await else {
        panic!()
    };
    let (id, rev) = (items[0].id, items[0].preview_rev);
    assert!(!items[0].edited);

    send(&mut ws, 2, Request::GetDevelop { id }).await;
    let Response::Develop(info) = response(&mut ws, 2).await else {
        panic!()
    };
    assert!(info.settings.is_default());
    assert_eq!((info.width, info.height), (96, 64));
    assert!(
        (5500.0..7500.0).contains(&info.as_shot_kelvin),
        "sRGB source ≈ D65: {}",
        info.as_shot_kelvin
    );

    // Live renders with arbitrary settings.
    let (status, before) = get_bytes(
        addr,
        &render_url(id, 1280, Some(&DevelopSettings::default())),
        &cookie,
    )
    .await;
    assert_eq!(status, 200);
    let brighter = DevelopSettings {
        exposure: 1.0,
        ..Default::default()
    };
    let (_, after) = get_bytes(addr, &render_url(id, 1280, Some(&brighter)), &cookie).await;
    assert!(mean_brightness(&after) > mean_brightness(&before) + 15.0);
    assert_eq!(
        http(
            addr,
            "GET",
            &format!("/render/{id}?s=zz"),
            &[("Cookie", &cookie)],
            ""
        )
        .await
        .status,
        400
    );
    assert_eq!(
        http(addr, "GET", &render_url(id, 640, None), &[], "")
            .await
            .status,
        401
    );
    assert_eq!(
        http(
            addr,
            "GET",
            &render_url(999_999, 640, None),
            &[("Cookie", &cookie)],
            ""
        )
        .await
        .status,
        404
    );

    // Save: the grid marks it edited immediately, then new previews arrive.
    send(
        &mut ws,
        3,
        Request::SetDevelop {
            ids: vec![id],
            settings: brighter.clone(),
            label: Some("Exposure".into()),
        },
    )
    .await;
    // The response, the "edited" event and the rebuilt-preview event can arrive in any
    // order (the rebuild runs in the background); collect until we've seen what we need.
    let (mut answered, mut rebuilt) = (false, None);
    while !answered || rebuilt.is_none() {
        match next(&mut ws).await {
            ServerMessage::Response { id: 3, body } => {
                assert_eq!(body, Ok(Response::Changed { count: 1 }));
                answered = true;
            }
            ServerMessage::Event(Event::PhotosChanged(items)) => {
                assert!(
                    items[0].edited,
                    "every update after saving marks the photo edited"
                );
                if items[0].preview_rev > rev {
                    rebuilt = Some(items);
                }
            }
            _ => {}
        }
    }
    let rebuilt = rebuilt.unwrap();

    // Saved edit is now what a plain render (and the preview) shows.
    let (_, saved) = get_bytes(addr, &render_url(id, 1280, None), &cookie).await;
    assert!((mean_brightness(&saved) - mean_brightness(&after)).abs() < 2.0);
    let (_, preview) = get_bytes(
        addr,
        &format!("/preview/{id}/512?r={}", rebuilt[0].preview_rev),
        &cookie,
    )
    .await;
    assert!(
        mean_brightness(&preview) > mean_brightness(&before) + 15.0,
        "preview shows the edit"
    );

    send(&mut ws, 4, Request::GetDevelop { id }).await;
    let Response::Develop(info) = response(&mut ws, 4).await else {
        panic!()
    };
    assert_eq!(info.settings, brighter);
}
