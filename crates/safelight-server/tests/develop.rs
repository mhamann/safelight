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

#[tokio::test(flavor = "multi_thread")]
async fn history_snapshots_presets_and_sync() {
    use safelight_protocol::SettingGroups;
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("Pictures");
    write_jpeg(&lib.join("a.jpg"), 30);
    write_jpeg(&lib.join("b.jpg"), 60);
    let catalog = tmp.path().join("catalog.sqlite");
    safelight_catalog::Catalog::open(&catalog)
        .unwrap()
        .scan(&lib, &Default::default(), &mut |_| {})
        .unwrap();
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &token).await;
    let mut other = connect(addr, &token).await;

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
    let ids: Vec<_> = items.iter().map(|i| i.id).collect();

    let edit = DevelopSettings {
        exposure: 0.5,
        contrast: 30.0,
        ..Default::default()
    };
    send(
        &mut ws,
        2,
        Request::SetDevelop {
            ids: vec![ids[0]],
            settings: edit.clone(),
            label: Some("Contrast".into()),
        },
    )
    .await;
    response(&mut ws, 2).await;

    // Snapshot, then history shows the edit and the snapshot.
    send(
        &mut ws,
        3,
        Request::SaveSnapshot {
            id: ids[0],
            name: "Base".into(),
            settings: edit.clone(),
        },
    )
    .await;
    let Response::History {
        id,
        entries,
        snapshots,
    } = response(&mut ws, 3).await
    else {
        panic!()
    };
    assert_eq!(id, ids[0]);
    assert_eq!(entries[0].label.as_deref(), Some("Contrast"));
    assert_eq!(entries[0].settings, edit);
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].settings, edit);

    // Presets: saved, broadcast to other clients, listed.
    send(
        &mut ws,
        4,
        Request::SavePreset {
            name: "Contrasty".into(),
            settings: edit.clone(),
            groups: SettingGroups::default(),
        },
    )
    .await;
    let Response::Presets(presets) = response(&mut ws, 4).await else {
        panic!()
    };
    assert_eq!(presets.len(), 1);
    let Event::PresetsChanged(seen) =
        event(&mut other, |e| matches!(e, Event::PresetsChanged(_))).await
    else {
        unreachable!()
    };
    assert_eq!(seen, presets);

    // Sync the look (not exposure) to the second photo.
    send(
        &mut ws,
        5,
        Request::ApplyDevelop {
            ids: vec![ids[1]],
            settings: edit.clone(),
            groups: presets[0].groups,
            label: Some("Preset: Contrasty".into()),
        },
    )
    .await;
    assert_eq!(response(&mut ws, 5).await, Response::Changed { count: 1 });
    send(&mut ws, 6, Request::GetDevelop { id: ids[1] }).await;
    let Response::Develop(info) = response(&mut ws, 6).await else {
        panic!()
    };
    assert_eq!(
        (info.settings.contrast, info.settings.exposure),
        (30.0, 0.0)
    );

    send(
        &mut ws,
        7,
        Request::DeleteSnapshot {
            snapshot: snapshots[0].id,
        },
    )
    .await;
    let Response::History { snapshots, .. } = response(&mut ws, 7).await else {
        panic!()
    };
    assert!(snapshots.is_empty());
    send(
        &mut ws,
        8,
        Request::DeletePreset {
            preset: presets[0].id,
        },
    )
    .await;
    assert_eq!(response(&mut ws, 8).await, Response::Presets(vec![]));
}

#[tokio::test(flavor = "multi_thread")]
async fn regions_render_at_full_resolution() {
    use safelight_protocol::region_url;
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("Pictures");
    // 96×64, green = x, blue = y (see write_jpeg).
    write_jpeg(&lib.join("a.jpg"), 0);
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
    let id = items[0].id;
    send(&mut ws, 2, Request::GetDevelop { id }).await;
    let Response::Develop(info) = response(&mut ws, 2).await else {
        panic!()
    };
    assert_eq!((info.full_width, info.full_height), (96, 64));

    // Auto suggests settings (nothing saved): tone changes, other settings stay.
    let base = DevelopSettings {
        vibrance: 25.0,
        ..DevelopSettings::default()
    };
    send(
        &mut ws,
        3,
        Request::Auto {
            id,
            settings: base.clone(),
            white_balance: true,
            tone: true,
        },
    )
    .await;
    let Response::AutoSettings { id: got, settings } = response(&mut ws, 3).await else {
        panic!("expected AutoSettings")
    };
    assert_eq!(got, id);
    assert_eq!(settings.vibrance, 25.0);
    assert!(matches!(
        settings.white_balance,
        safelight_pipeline::WhiteBalance::Temperature { .. }
    ));
    assert_ne!(settings, base);

    let settings = DevelopSettings::default();
    let (status, jpeg) = get_bytes(
        addr,
        &region_url(id, (0.5, 0.25, 0.25, 0.5), &settings),
        &cookie,
    )
    .await;
    assert_eq!(status, 200);
    let img = image::load_from_memory(&jpeg).unwrap().to_rgb8();
    assert_eq!(
        img.dimensions(),
        (24, 32),
        "1:1 pixels of the requested quarter"
    );
    // Top-left of the crop is source pixel (48, 16), so (2, 2) is (50, 18).
    let p = img.get_pixel(2, 2).0;
    assert!(
        (p[1] as i32 - 50).abs() <= 6 && (p[2] as i32 - 18).abs() <= 6,
        "{p:?}"
    );

    // A crop applies to the upright photo after develop: the left half of 96×64.
    let cropped = DevelopSettings {
        crop: safelight_pipeline::Crop {
            left: 0.5,
            ..safelight_pipeline::Crop::FULL
        },
        ..DevelopSettings::default()
    };
    let (status, jpeg) = get_bytes(
        addr,
        &safelight_protocol::render_url(id, 2560, Some(&cropped)),
        &cookie,
    )
    .await;
    assert_eq!(status, 200);
    let img = image::load_from_memory(&jpeg).unwrap().to_rgb8();
    assert_eq!(img.dimensions(), (48, 64));
    let g = img.get_pixel(2, 2).0[1] as i32;
    assert!(
        (g - 50).abs() <= 8,
        "right half: (2, 2) is source x 50, got green {g}"
    );

    // The same region as a proxy tile, for zooming on the GPU: same pixels, linear.
    let (status, tile) = get_bytes(
        addr,
        &safelight_protocol::region_proxy_url(id, (0.5, 0.25, 0.25, 0.5), false, &[]),
        &cookie,
    )
    .await;
    assert_eq!(status, 200);
    let scene = safelight_pipeline::proxy::decode(&tile).expect("valid proxy");
    assert_eq!((scene.width, scene.height), (24, 32));
    let at = |x: usize, y: usize| scene.pixels[y * scene.width + x];
    assert!(at(20, 2)[1] > at(2, 2)[1], "green grows with x");
    assert!(at(2, 28)[2] > at(2, 2)[2], "blue grows with y");

    // Spot removal is baked into tiles, from sources outside them: clone the left
    // edge of the photo (dark: x ≈ 0) onto the tile's middle.
    let spot = safelight_pipeline::spots::Spot {
        dest: [0.625, 0.5],
        source: [0.1, 0.5],
        radius: 0.05,
        feather: 0.0,
        opacity: 1.0,
        mode: safelight_pipeline::spots::SpotMode::Clone,
    };
    let (status, tile) = get_bytes(
        addr,
        &safelight_protocol::region_proxy_url(id, (0.5, 0.25, 0.25, 0.5), false, &[spot]),
        &cookie,
    )
    .await;
    assert_eq!(status, 200);
    let spotted = safelight_pipeline::proxy::decode(&tile).expect("valid proxy");
    let at2 = |x: usize, y: usize| spotted.pixels[y * spotted.width + x];
    assert!(
        at2(12, 16)[1] < at(12, 16)[1] * 0.5,
        "cloned from the dark edge: {:?} vs {:?}",
        at2(12, 16),
        at(12, 16)
    );
    assert_eq!(at2(1, 1), at(1, 1), "outside the spot");
    let path = format!("/proxy/{id}/region?r=0,0,1,1&spots=zz");
    assert_eq!(get_bytes(addr, &path, &cookie).await.0, 400);

    for bad in ["1,2", "0,0,0,0.5", "0,0,2,1", "x,0,1,1"] {
        let path = format!("/render/{id}?region={bad}");
        assert_eq!(get_bytes(addr, &path, &cookie).await.0, 400, "{bad}");
        let path = format!("/proxy/{id}/region?r={bad}");
        assert_eq!(get_bytes(addr, &path, &cookie).await.0, 400, "{bad}");
    }
}
