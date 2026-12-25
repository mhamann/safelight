//! Uploading from a browser (a phone's camera roll): plan by hash, send the wanted files
//! in chunks (resuming at the server's offset), then import.

mod common;

use std::net::SocketAddr;

use common::*;
use safelight_protocol::{Event, Request, Response, ServerMessage, UploadFile, upload_url};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// PUT raw bytes as the signed-in browser; returns (status, body).
async fn put(addr: SocketAddr, token: &str, path: &str, body: &[u8]) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "PUT {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nCookie: {}\r\nContent-Length: {}\r\n\r\n",
        cookie(token),
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or_default().to_owned();
    (status, body)
}

fn chosen(name: &str, bytes: &[u8]) -> UploadFile {
    UploadFile {
        name: name.into(),
        size: bytes.len() as u64,
        hash: *blake3::hash(bytes).as_bytes(),
        modified_ms: 1_766_000_000_000,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn upload_from_a_browser_sends_only_what_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let library = tmp.path().join("Pictures");
    write_jpeg(&library.join("2024/old.jpg"), 1);
    let catalog = tmp.path().join("catalog.sqlite");
    safelight_catalog::Catalog::open(&catalog)
        .unwrap()
        .scan(&library, &Default::default(), &mut |_| {})
        .unwrap();
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &token).await;

    // The camera roll: a photo the library has, a new one, another new one that
    // will arrive damaged, and something that isn't a photo.
    let old = std::fs::read(library.join("2024/old.jpg")).unwrap();
    let tmp_photos = tmp.path().join("phone");
    write_jpeg(&tmp_photos.join("IMG_0002.JPG"), 2);
    write_jpeg(&tmp_photos.join("IMG_0003.JPG"), 3);
    let mut new = std::fs::read(tmp_photos.join("IMG_0002.JPG")).unwrap();
    new.extend(std::iter::repeat_n(7u8, 100_000));
    let third = std::fs::read(tmp_photos.join("IMG_0003.JPG")).unwrap();
    let files = vec![
        chosen("IMG_0001.JPG", &old),
        chosen("IMG_0002.JPG", &new),
        chosen("notes.txt", b"hello"),
        chosen("IMG_0003.JPG", &third),
    ];
    let destination = library.canonicalize().unwrap().display().to_string();
    send(
        &mut ws,
        1,
        Request::PlanUpload {
            files,
            destination,
            convert_to_dng: false,
        },
    )
    .await;
    let Response::UploadPlan {
        job,
        wanted,
        already_in_library,
        skipped,
    } = response(&mut ws, 1).await
    else {
        panic!()
    };
    assert_eq!(wanted, [1, 3]);
    assert_eq!((already_in_library, skipped), (1, 1));

    // Not signed in: refused. Not wanted: refused.
    // (Small bodies: refusals come before the body is read.)
    let (status, _) = put(addr, "0".repeat(64).as_str(), &upload_url(&job, 1, 0), b"x").await;
    assert_eq!(status, 401);
    assert_eq!(
        put(addr, &token, &upload_url(&job, 0, 0), b"x").await.0,
        404
    );

    // The new photo in two chunks; a resend at a stale offset learns where to go on.
    let half = new.len() / 2;
    assert_eq!(
        put(addr, &token, &upload_url(&job, 1, 0), &new[..half]).await,
        (200, half.to_string())
    );
    assert_eq!(
        put(addr, &token, &upload_url(&job, 1, 0), &new[..half]).await,
        (409, half.to_string())
    );
    assert_eq!(
        put(
            addr,
            &token,
            &upload_url(&job, 1, half as u64),
            &new[half..]
        )
        .await,
        (201, new.len().to_string())
    );
    // The damaged one is caught by its hash.
    let mut damaged = third.clone();
    damaged[10] ^= 0xff;
    assert_eq!(
        put(addr, &token, &upload_url(&job, 3, 0), &damaged).await.0,
        422
    );

    send(&mut ws, 2, Request::FinishUpload { job: job.clone() }).await;
    assert_eq!(response(&mut ws, 2).await, Response::ImportStarted);
    let Event::ImportFinished {
        imported,
        failed,
        error,
        ..
    } = event(&mut ws, |e| matches!(e, Event::ImportFinished { .. })).await
    else {
        unreachable!()
    };
    assert_eq!((imported, failed, error), (1, 1, None));
    let landed: Vec<_> = walkdir(&library)
        .into_iter()
        .filter(|p| p.ends_with("IMG_0002.JPG"))
        .collect();
    assert_eq!(landed.len(), 1);
    assert_eq!(std::fs::read(&landed[0]).unwrap(), new);
    assert!(!tmp.path().join(".catalog.staging").exists());

    // Finished uploads are gone.
    send(&mut ws, 3, Request::FinishUpload { job }).await;
    loop {
        match next(&mut ws).await {
            ServerMessage::Response { id: 3, body } => break assert!(body.is_err()),
            ServerMessage::Event(_) => {}
            other => panic!("{other:?}"),
        }
    }
}

fn walkdir(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walkdir(&p));
        } else {
            out.push(p);
        }
    }
    out
}
