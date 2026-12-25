//! Uploading from a browser (a phone's camera roll): ask which files are new, send them in
//! parts reading each once, and have them imported as they arrive.

mod common;

use std::net::SocketAddr;
use std::path::Path;

use common::*;
use safelight_protocol::{Event, Request, Response, ServerMessage, UploadPart};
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

fn part<'a>(job: &'a str, index: u32, offset: u64, name: &'a str, file: &[u8]) -> UploadPart<'a> {
    UploadPart {
        job,
        index,
        offset,
        name,
        size: file.len() as u64,
        modified_ms: 1_766_000_000_000,
        hash: None,
    }
}

/// A file in one part.
fn whole<'a>(job: &'a str, index: u32, name: &'a str, file: &[u8]) -> UploadPart<'a> {
    UploadPart {
        hash: Some(*blake3::hash(file).as_bytes()),
        ..part(job, index, 0, name, file)
    }
}

/// A library with one photo, `2024/old.jpg`, and an account to sign in with.
async fn library(tmp: &Path) -> (SocketAddr, String, std::path::PathBuf) {
    let library = tmp.join("Pictures");
    write_jpeg(&library.join("2024/old.jpg"), 1);
    let catalog = tmp.join("catalog.sqlite");
    safelight_catalog::Catalog::open(&catalog)
        .unwrap()
        .scan(&library, &Default::default(), &mut |_| {})
        .unwrap();
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    (addr, token, library)
}

fn photo(tmp: &Path, seed: u8) -> Vec<u8> {
    let path = tmp.join(format!("phone/{seed}.jpg"));
    write_jpeg(&path, seed);
    std::fs::read(path).unwrap()
}

fn begin(library: &Path) -> Request {
    Request::StartUpload {
        files: 2,
        bytes: 1000,
        destination: library.canonicalize().unwrap().display().to_string(),
        convert_to_dng: false,
    }
}

fn found(library: &Path, name: &str) -> Vec<std::path::PathBuf> {
    walkdir(library)
        .into_iter()
        .filter(|p| p.ends_with(name))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_are_imported_as_they_arrive() {
    let tmp = tempfile::tempdir().unwrap();
    let (addr, token, library) = library(tmp.path()).await;
    let mut ws = connect(addr, &token).await;

    // Which are new: told from the start of each file.
    let old = library.join("2024/old.jpg");
    let mut new = photo(tmp.path(), 2);
    new.extend(std::iter::repeat_n(7u8, 400_000));
    let third = photo(tmp.path(), 3);
    let head = |b: &[u8]| {
        let start = &b[..b.len().min(safelight_core::peek::HEAD as usize)];
        (b.len() as u64, *blake3::hash(start).as_bytes())
    };
    let files = vec![safelight_catalog::head_of(&old).unwrap(), head(&new)];
    send(&mut ws, 1, Request::HaveFiles { files }).await;
    assert_eq!(
        response(&mut ws, 1).await,
        Response::Have(vec![true, false])
    );

    send(&mut ws, 2, begin(&library)).await;
    let Response::UploadStarted { job } = response(&mut ws, 2).await else {
        panic!()
    };
    let name = "IMG 2 & more.JPG";
    let half = new.len() / 2;
    let first = part(&job, 0, 0, name, &new).url();
    // Not signed in: refused. (Small bodies: refusals come before the body is read.)
    assert_eq!(put(addr, &"0".repeat(64), &first, b"x").await.0, 401);
    // In two parts; one sent again because its answer got lost says where things are.
    let second = UploadPart {
        hash: Some(*blake3::hash(&new).as_bytes()),
        ..part(&job, 0, half as u64, name, &new)
    }
    .url();
    assert_eq!(put(addr, &token, &second, b"x").await, (409, "0".into()));
    assert_eq!(
        put(addr, &token, &first, &new[..half]).await,
        (200, half.to_string())
    );
    // From the beginning again, as a page does that lost track.
    assert_eq!(
        put(addr, &token, &first, &new[..half]).await,
        (200, half.to_string())
    );
    assert_eq!(put(addr, &token, &second, &new[half..]).await.0, 201);
    assert_eq!(
        put(addr, &token, &second, &new[half..]).await.0,
        201,
        "had it"
    );

    // It's in the library while the next is still on its way.
    event(&mut ws, |e| *e == Event::LibraryChanged).await;
    let landed = found(&library, name);
    assert_eq!(landed.len(), 1);
    assert_eq!(std::fs::read(&landed[0]).unwrap(), new);

    // Damaged on the way: caught, and good when sent again.
    let mut damaged = third.clone();
    damaged[10] ^= 0xff;
    let url = whole(&job, 1, "IMG_0003.JPG", &third).url();
    assert_eq!(put(addr, &token, &url, &damaged).await.0, 422);
    assert_eq!(put(addr, &token, &url, &third).await.0, 201);
    // The library's own photo, sent anyway: recognized. Same name as another: both kept.
    let bytes = std::fs::read(&old).unwrap();
    let url = whole(&job, 2, "old.jpg", &bytes).url();
    assert_eq!(put(addr, &token, &url, &bytes).await.0, 201);
    let other = photo(tmp.path(), 4);
    let url = whole(&job, 3, "IMG_0003.JPG", &other).url();
    assert_eq!(put(addr, &token, &url, &other).await.0, 201);

    send(&mut ws, 3, Request::FinishUpload { job: job.clone() }).await;
    assert_eq!(response(&mut ws, 3).await, Response::ImportStarted);
    let done = event(&mut ws, |e| matches!(e, Event::ImportFinished { .. })).await;
    assert_eq!(
        done,
        Event::ImportFinished {
            imported: 3,
            converted: 0,
            already_in_library: 1,
            failed: 0,
            error: None
        }
    );
    assert_eq!(found(&library, "IMG_0003.JPG").len(), 1);
    assert_eq!(found(&library, "IMG_0003-2.JPG").len(), 1);
    assert!(!tmp.path().join(".catalog.staging").exists());

    // It's over: a page that comes back starts another.
    assert_eq!(put(addr, &token, &first, b"x").await.0, 404);
    send(&mut ws, 4, Request::FinishUpload { job }).await;
    loop {
        match next(&mut ws).await {
            ServerMessage::Response { id: 4, body } => break assert!(body.is_err()),
            ServerMessage::Event(_) => {}
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_upload_keeps_what_arrived() {
    let tmp = tempfile::tempdir().unwrap();
    let (addr, token, library) = library(tmp.path()).await;
    let mut ws = connect(addr, &token).await;
    send(&mut ws, 1, begin(&library)).await;
    let Response::UploadStarted { job } = response(&mut ws, 1).await else {
        panic!()
    };
    let (two, three) = (photo(tmp.path(), 2), photo(tmp.path(), 3));
    let url = whole(&job, 0, "two.jpg", &two).url();
    assert_eq!(put(addr, &token, &url, &two).await.0, 201);
    let url = part(&job, 1, 0, "three.jpg", &three).url();
    assert_eq!(put(addr, &token, &url, &three[..50]).await.0, 200);
    send(&mut ws, 2, Request::CancelUpload { job }).await;
    response(&mut ws, 2).await;
    let done = event(&mut ws, |e| matches!(e, Event::ImportFinished { .. })).await;
    assert!(
        matches!(done, Event::ImportFinished { imported: 1, .. }),
        "{done:?}"
    );
    assert_eq!(found(&library, "two.jpg").len(), 1);
    assert!(found(&library, "three.jpg").is_empty());
    assert!(!tmp.path().join(".catalog.staging").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_stopped_server_left_is_imported() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, _, library) = library(tmp.path()).await;
    let left = tmp.path().join(".catalog.staging/upload-0123456789abcdef");
    std::fs::create_dir_all(left.join(".shelf")).unwrap();
    std::fs::write(left.join(".shelf/two.jpg"), photo(tmp.path(), 2)).unwrap();
    std::fs::write(left.join("7.part"), b"half a photo").unwrap();
    let to = library.canonicalize().unwrap();
    std::fs::write(left.join(".job"), format!("{}\n\n", to.display())).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = safelight_server::ServerConfig {
        catalog: tmp.path().join("catalog.sqlite"),
        addr: listener.local_addr().unwrap(),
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
    for _ in 0..100 {
        if !left.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(!left.exists());
    assert_eq!(found(&library, "two.jpg").len(), 1);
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
