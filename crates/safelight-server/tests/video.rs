//! Videos stream from `/video/{id}`: signed in only, with range requests.

mod common;

use common::*;

#[tokio::test(flavor = "multi_thread")]
async fn videos_stream_with_ranges() {
    let Some(ffmpeg) = safelight_decode::video::find_tool("ffmpeg") else {
        eprintln!("no ffmpeg: skipping");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("Pictures");
    std::fs::create_dir_all(&lib).unwrap();
    write_jpeg(&lib.join("a.jpg"), 1);
    let made = std::process::Command::new(ffmpeg)
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=10",
            "-t",
            "2",
        ])
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-y"])
        .arg(lib.join("clip.mp4"))
        .status()
        .unwrap();
    if !made.success() {
        eprintln!("this ffmpeg can't make the test clip: skipping");
        return;
    }
    let catalog = tmp.path().join("catalog.sqlite");
    let mut cat = safelight_catalog::Catalog::open(&catalog).unwrap();
    cat.scan(&lib, &Default::default(), &mut |_| {}).unwrap();
    let items = cat.grid(&Default::default()).unwrap();
    let video = items.iter().find(|i| i.duration.is_some()).unwrap().id;
    let photo = items.iter().find(|i| i.duration.is_none()).unwrap().id;
    drop(cat);
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let path = format!("/video/{video}");
    assert_eq!(http(addr, "GET", &path, &[], "").await.status, 401);
    let token = login(addr, "matt", "correct horse battery").await;
    let auth = cookie(&token);
    let part = http(
        addr,
        "GET",
        &path,
        &[("Cookie", &auth), ("Range", "bytes=0-99")],
        "",
    )
    .await;
    assert_eq!(part.status, 206);
    assert_eq!(part.header("content-length").as_deref(), Some("100"));
    assert_eq!(part.header("content-type").as_deref(), Some("video/mp4"));
    let not_video = http(
        addr,
        "GET",
        &format!("/video/{photo}"),
        &[("Cookie", &auth)],
        "",
    )
    .await;
    assert_eq!(not_video.status, 404);
}
