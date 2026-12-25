//! A paired computer (`safelight agent`): pairing by code, showing up online, browsing
//! its shared folders through the server, and unpairing.

mod common;

use std::time::Duration;

use common::*;
use safelight_agent::{Config, Ended};
use safelight_protocol::{Event, Request, Response, ServerMessage};

/// The response to request `id`, success or failure.
async fn answer(ws: &mut Ws, id: u32) -> Result<Response, String> {
    loop {
        if let ServerMessage::Response { id: got, body } = next(ws).await {
            assert_eq!(got, id);
            return body;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_browse_and_unpair_a_computer() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = tmp.path().join("catalog.sqlite");
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &token).await;
    let server = format!("http://{addr}");

    // The agent asks to pair and shows a code...
    let (code_tx, mut code_rx) = tokio::sync::mpsc::unbounded_channel();
    let pairing = tokio::spawn({
        let server = server.clone();
        async move {
            safelight_agent::pair(&server, "Studio PC", None, move |code, expires| {
                assert!(expires >= 60);
                let _ = code_tx.send(code.to_owned());
            })
            .await
        }
    });
    let code = tokio::time::timeout(Duration::from_secs(10), code_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(code.len(), 9, "{code}");

    // ...a wrong code is refused...
    send(
        &mut ws,
        1,
        Request::PairAgent {
            code: "AAAA-AAAA".into(),
        },
    )
    .await;
    assert!(
        answer(&mut ws, 1)
            .await
            .unwrap_err()
            .contains("No computer")
    );

    // ...and the right one, typed loosely, pairs it.
    let typed = code.to_lowercase().replace('-', " ");
    send(&mut ws, 2, Request::PairAgent { code: typed }).await;
    let Response::AgentPaired { id, name } = response(&mut ws, 2).await else {
        panic!()
    };
    assert_eq!(name, "Studio PC");
    let mut config: Config = pairing.await.unwrap().unwrap();
    assert_eq!(config.agent_id, id);
    // A code works once.
    send(&mut ws, 3, Request::PairAgent { code }).await;
    assert!(answer(&mut ws, 3).await.is_err());

    // Share a folder and connect.
    let shared = tmp.path().join("Pictures");
    write_jpeg(&shared.join("2026/a.jpg"), 1);
    std::fs::create_dir_all(tmp.path().join("Private")).unwrap();
    config.share(&shared).unwrap();
    let config_path = tmp.path().join("agent/agent.json");
    config.save(&config_path).unwrap();
    let agent = tokio::spawn({
        let path = config_path.clone();
        async move { safelight_agent::serve_once(&path, |_| {}).await }
    });
    event(&mut ws, |e| *e == Event::AgentsChanged).await;
    send(&mut ws, 4, Request::Agents).await;
    let Response::Agents(list) = response(&mut ws, 4).await else {
        panic!()
    };
    assert_eq!(list.len(), 1);
    assert!(list[0].online);
    assert_eq!(list[0].platform.as_deref(), Some(std::env::consts::OS));
    let shared = shared.canonicalize().unwrap().display().to_string();
    assert_eq!(list[0].shared, vec![shared.clone()]);

    // Browse it from the app: shared folders are starting points...
    let browse = |path: Option<String>| Request::Browse {
        path,
        agent: Some(id),
    };
    send(&mut ws, 5, browse(None)).await;
    let Response::Directory(start) = response(&mut ws, 5).await else {
        panic!()
    };
    assert!(start.entries.iter().any(|e| e.path == shared));
    send(&mut ws, 6, browse(Some(format!("{shared}/2026")))).await;
    let Response::Directory(inside) = response(&mut ws, 6).await else {
        panic!()
    };
    assert_eq!(inside.photo_count, 1);
    // ...and nothing else on that computer is.
    let private = tmp.path().join("Private").display().to_string();
    send(&mut ws, 7, browse(Some(private))).await;
    assert!(
        answer(&mut ws, 7)
            .await
            .unwrap_err()
            .contains("isn't shared")
    );

    // Unpairing hangs up on it for good.
    send(&mut ws, 8, Request::ForgetAgent { id }).await;
    response(&mut ws, 8).await;
    match tokio::time::timeout(Duration::from_secs(10), agent)
        .await
        .unwrap()
        .unwrap()
    {
        Ended::Refused(why) => assert!(why.contains("removed"), "{why}"),
        Ended::Lost(e) => panic!("expected a refusal, got {e:#}"),
    }
    // Reconnecting is refused too.
    match safelight_agent::serve_once(&config_path, |_| {}).await {
        Ended::Refused(why) => assert!(why.contains("pair it again"), "{why}"),
        Ended::Lost(e) => panic!("expected a refusal, got {e:#}"),
    }
    send(&mut ws, 9, browse(None)).await;
    assert!(
        answer(&mut ws, 9)
            .await
            .unwrap_err()
            .contains("isn't connected")
    );
}

/// Pair an agent sharing `shared` and connect it; returns its id.
async fn paired_agent(
    addr: std::net::SocketAddr,
    ws: &mut Ws,
    dir: &std::path::Path,
    shared: &std::path::Path,
) -> i64 {
    paired_agent_task(addr, ws, dir, shared).await.0
}

/// [`paired_agent`], with the task running the agent (abort it to disconnect).
async fn paired_agent_task(
    addr: std::net::SocketAddr,
    ws: &mut Ws,
    dir: &std::path::Path,
    shared: &std::path::Path,
) -> (i64, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let (code_tx, mut code_rx) = tokio::sync::mpsc::unbounded_channel();
    let server = format!("http://{addr}");
    let pairing = tokio::spawn(async move {
        safelight_agent::pair(&server, "Laptop", None, move |code, _| {
            let _ = code_tx.send(code.to_owned());
        })
        .await
    });
    let code = code_rx.recv().await.unwrap();
    send(ws, 900, Request::PairAgent { code }).await;
    response(ws, 900).await;
    let mut config = pairing.await.unwrap().unwrap();
    config.share(shared).unwrap();
    let path = dir.join("agent.json");
    config.save(&path).unwrap();
    let task = tokio::spawn(async move { safelight_agent::run(&path).await });
    // (Pairing itself announces a change too: wait until it's actually connected.)
    for n in 0.. {
        send(ws, 901 + n, Request::Agents).await;
        let online = loop {
            if let ServerMessage::Response { id, body } = next(ws).await
                && id == 901 + n
            {
                let Ok(Response::Agents(list)) = body else {
                    panic!("{body:?}")
                };
                break list.iter().any(|a| a.id == config.agent_id && a.online);
            }
        };
        if online {
            break;
        }
        assert!(n < 100, "the agent never connected");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (config.agent_id, task)
}

#[tokio::test(flavor = "multi_thread")]
async fn import_from_a_computer_sends_only_what_is_missing() {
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

    // On the other computer: a trip folder with one photo the library has, two new
    // ones (one of them big enough to arrive in several chunks), and a copy.
    let trip = tmp.path().join("laptop/Trip");
    write_jpeg(&trip.join("Day1/same-as-old.jpg"), 1);
    write_jpeg(&trip.join("Day1/a.jpg"), 2);
    write_jpeg(&trip.join("Day1/a-copy.jpg"), 2);
    let mut big = std::fs::read(trip.join("Day1/a.jpg")).unwrap();
    big.extend((0..3_000_000u64).map(|i| (i * 7919 % 251) as u8)); // after EOI: still a JPEG
    std::fs::write(trip.join("Day1/b.jpg"), &big).unwrap();
    let id = paired_agent(addr, &mut ws, &tmp.path().join("laptop"), &trip).await;
    let source = trip.canonicalize().unwrap().display().to_string();
    let library_path = library.canonicalize().unwrap();

    // A file the last try got partway through resumes; one that arrived corrupted
    // is caught by its hash. (Staging is keyed by computer and folder.)
    let key = blake3::hash(format!("{id}\n{source}").as_bytes()).to_hex();
    let staging = tmp
        .path()
        .join(".catalog.staging")
        .join(format!("agent-{id}-{}", &key[..16]))
        .join("Day1");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join(".b.jpg.part"), &big[..1_500_000]).unwrap();

    let import = |source: &str| Request::Import {
        source: source.to_owned(),
        destination: library_path.display().to_string(),
        convert_to_dng: false,
        agent: Some(id),
    };
    let look = Request::LookInto {
        path: source.clone(),
        agent: Some(id),
    };
    send(&mut ws, 1, look.clone()).await;
    let Response::Look(seen) = response(&mut ws, 1).await else {
        panic!()
    };
    assert_eq!(seen.files.len(), 4);
    assert_eq!(seen.files.iter().filter(|f| f.new).count(), 2, "{seen:?}");
    // With pictures of them; only of what's shared.
    let url = safelight_protocol::source_picture_url(&source, "Day1/a.jpg", Some(id));
    assert_eq!(
        get_raw(addr, &url, &[("Cookie", &cookie(&token))]).await.0,
        200
    );
    let library_photo = library_path.display().to_string();
    let url = safelight_protocol::source_picture_url(&library_photo, "2024/old.jpg", Some(id));
    assert_eq!(
        get_raw(addr, &url, &[("Cookie", &cookie(&token))]).await.0,
        404
    );

    send(&mut ws, 2, import(&source)).await;
    assert_eq!(response(&mut ws, 2).await, Response::ImportStarted);
    let finished = event(&mut ws, |e| matches!(e, Event::ImportFinished { .. })).await;
    let Event::ImportFinished {
        imported,
        failed,
        error,
        ..
    } = finished
    else {
        unreachable!()
    };
    assert_eq!((imported, failed, error), (2, 0, None));
    // In dated folders (these test JPEGs carry no date: the file's own), whole.
    let imported: Vec<std::path::PathBuf> = walk(&library_path)
        .into_iter()
        .filter(|p| !p.ends_with("2024/old.jpg"))
        .collect();
    assert_eq!(imported.len(), 2, "{imported:?}");
    let b = imported.iter().find(|p| p.ends_with("b.jpg")).unwrap();
    assert_eq!(std::fs::read(b).unwrap(), big, "resumed upload is intact");
    assert!(!staging.exists(), "staging is cleaned up");
    assert!(!tmp.path().join(".catalog.staging").exists());

    // Again: nothing left to send.
    send(&mut ws, 3, look).await;
    let Response::Look(seen) = response(&mut ws, 3).await else {
        panic!()
    };
    assert!(seen.files.iter().all(|f| !f.new));

    // A corrupt partial upload is refused, not imported.
    write_jpeg(&trip.join("Day2/c.jpg"), 3);
    let day2_source = format!("{source}/Day2");
    let key2 = blake3::hash(format!("{id}\n{day2_source}").as_bytes()).to_hex();
    let staging2 = tmp
        .path()
        .join(".catalog.staging")
        .join(format!("agent-{id}-{}", &key2[..16]));
    std::fs::create_dir_all(&staging2).unwrap();
    let c_len = std::fs::metadata(trip.join("Day2/c.jpg")).unwrap().len() as usize;
    std::fs::write(staging2.join(".c.jpg.part"), vec![0u8; c_len / 2]).unwrap();
    send(&mut ws, 4, import(&day2_source)).await;
    assert_eq!(response(&mut ws, 4).await, Response::ImportStarted);
    let Event::ImportFinished {
        imported, failed, ..
    } = event(&mut ws, |e| matches!(e, Event::ImportFinished { .. })).await
    else {
        unreachable!()
    };
    assert_eq!((imported, failed), (0, 1));
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else if !p.file_name().unwrap().to_string_lossy().starts_with('.') {
            out.push(p);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computers_folder_stays_there_and_is_cataloged_here() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = tmp.path().join("catalog.sqlite");
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &token).await;

    let pictures = tmp.path().join("laptop/Pictures");
    write_jpeg(&pictures.join("2026/a.jpg"), 1);
    write_jpeg(&pictures.join("2026/b.jpg"), 2);
    let laptop = tmp.path().join("laptop");
    let id = paired_agent(addr, &mut ws, &laptop, &pictures).await;
    let there = pictures.canonicalize().unwrap().display().to_string();

    // Not shared: refused.
    send(
        &mut ws,
        1,
        Request::AddAgentFolder {
            agent: id,
            path: tmp.path().display().to_string(),
        },
    )
    .await;
    let e = answer(&mut ws, 1).await.unwrap_err();
    assert!(e.contains("isn't shared"), "{e}");

    send(
        &mut ws,
        2,
        Request::AddAgentFolder {
            agent: id,
            path: there.clone(),
        },
    )
    .await;
    assert_eq!(response(&mut ws, 2).await, Response::ScanStarted);
    let finished = event(&mut ws, |e| matches!(e, Event::ScanFinished { .. })).await;
    assert!(
        matches!(
            finished,
            Event::ScanFinished {
                added: 2,
                failed: 0,
                ..
            }
        ),
        "{finished:?}"
    );

    // Its photos are in the grid with previews made over there; its folder is in the
    // sidebar, but not among import destinations.
    send(
        &mut ws,
        3,
        Request::Grid {
            filter: Default::default(),
        },
    )
    .await;
    let Response::Grid { items } = response(&mut ws, 3).await else {
        panic!()
    };
    assert_eq!(items.len(), 2);
    let (status, _, jpeg) = get_raw(
        addr,
        &format!("/preview/{}/512", items[0].id),
        &[("Cookie", &cookie(&token))],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
    send(&mut ws, 4, Request::Sidebar).await;
    let Response::Sidebar(sidebar) = response(&mut ws, 4).await else {
        panic!()
    };
    assert!(sidebar.roots.is_empty(), "{:?}", sidebar.roots);
    let root_path = format!("agent:{id}:{there}");
    assert!(
        sidebar
            .folders
            .iter()
            .any(|f| f.root_path == root_path && f.rel_path == "2026"),
        "{:?}",
        sidebar.folders
    );

    // A photo dropped in there arrives by itself: the agent watches its kept folders
    // and the server rescans that one. (FSEvents can miss the very first change after
    // a watch starts: try again with another.)
    let mut arrived = false;
    for n in 0..3u8 {
        write_jpeg(&pictures.join(format!("2026/new-{n}.jpg")), 10 + n);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            let Ok(Some(Ok(msg))) = tokio::time::timeout(
                Duration::from_secs(1),
                futures_util::StreamExt::next(&mut ws),
            )
            .await
            else {
                continue;
            };
            if let tokio_tungstenite::tungstenite::Message::Binary(b) = msg
                && let Ok(ServerMessage::Event(Event::ScanFinished { added, .. })) =
                    safelight_protocol::decode(&b)
                && added >= 1
            {
                arrived = true;
                break;
            }
        }
        if arrived {
            break;
        }
    }
    assert!(
        arrived,
        "a new photo in a kept folder should be scanned without Rescan"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn originals_kept_on_a_computer_are_fetched_when_needed() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = tmp.path().join("catalog.sqlite");
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &token).await;

    let pictures = tmp.path().join("laptop/Pictures");
    write_jpeg(&pictures.join("a.jpg"), 1);
    write_jpeg(&pictures.join("b.jpg"), 2);
    let (id, agent) = paired_agent_task(addr, &mut ws, &tmp.path().join("laptop"), &pictures).await;
    let there = pictures.canonicalize().unwrap().display().to_string();
    send(
        &mut ws,
        1,
        Request::AddAgentFolder {
            agent: id,
            path: there,
        },
    )
    .await;
    response(&mut ws, 1).await;
    event(&mut ws, |e| matches!(e, Event::ScanFinished { .. })).await;
    send(
        &mut ws,
        2,
        Request::Grid {
            filter: Default::default(),
        },
    )
    .await;
    let Response::Grid { items } = response(&mut ws, 2).await else {
        panic!()
    };
    let (a, b) = (items[0].id, items[1].id);
    let auth = [("Cookie", cookie(&token))];
    let auth: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();

    // Export and Develop's editing proxy need the original: it's fetched and cached.
    let (status, _, jpeg) = get_raw(addr, &format!("/export/{a}?size=64"), &auth).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&jpeg));
    assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
    let cached: Vec<_> = std::fs::read_dir(tmp.path().join("catalog.originals"))
        .unwrap()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert_eq!(cached.len(), 1);
    let (status, _, _) = get_raw(addr, &format!("/proxy/{a}"), &auth).await;
    assert_eq!(status, 200);

    // With the computer gone, what was fetched still works; the rest says why not.
    agent.abort();
    for _ in 0..100 {
        send(&mut ws, 3, Request::Agents).await;
        let offline = loop {
            if let ServerMessage::Response { id: 3, body } = next(&mut ws).await {
                let Ok(Response::Agents(list)) = body else {
                    panic!()
                };
                break !list[0].online;
            }
        };
        if offline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, _, _) = get_raw(addr, &format!("/export/{a}?size=64"), &auth).await;
    assert_eq!(status, 200);
    let (status, _, body) = get_raw(addr, &format!("/export/{b}?size=64"), &auth).await;
    let body = String::from_utf8_lossy(&body);
    assert_ne!(status, 200);
    assert!(body.contains("isn't connected"), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_on_a_computer_can_be_left_out_and_brought_back() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = tmp.path().join("catalog.sqlite");
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &token).await;

    let pictures = tmp.path().join("laptop/Pictures");
    write_jpeg(&pictures.join("2026/a.jpg"), 1);
    write_jpeg(&pictures.join("cache/b.jpg"), 2);
    write_jpeg(&pictures.join("cache/deep/c.jpg"), 3);
    let id = paired_agent(addr, &mut ws, &tmp.path().join("laptop"), &pictures).await;
    let there = pictures.canonicalize().unwrap().display().to_string();
    let add = Request::AddAgentFolder {
        agent: id,
        path: there.clone(),
    };
    send(&mut ws, 1, add).await;
    response(&mut ws, 1).await;
    let scanned = |e: &Event| matches!(e, Event::ScanFinished { .. });
    assert!(matches!(
        event(&mut ws, scanned).await,
        Event::ScanFinished { added: 3, .. }
    ));

    let cache = format!("agent:{id}:{there}/cache");
    send(
        &mut ws,
        2,
        Request::ExclusionImpact {
            path: cache.clone(),
        },
    )
    .await;
    assert_eq!(
        response(&mut ws, 2).await,
        Response::ExclusionImpact {
            photos: 2,
            edited: 0
        }
    );
    send(
        &mut ws,
        3,
        Request::ExcludeFolder {
            path: cache.clone(),
        },
    )
    .await;
    assert_eq!(response(&mut ws, 3).await, Response::Changed { count: 2 });
    assert!(
        pictures.join("cache/b.jpg").exists(),
        "files aren't touched"
    );

    // A rescan leaves it out...
    send(&mut ws, 4, Request::Rescan).await;
    response(&mut ws, 4).await;
    let finished = event(&mut ws, scanned).await;
    assert!(
        matches!(
            finished,
            Event::ScanFinished {
                added: 0,
                missing: 0,
                ..
            }
        ),
        "{finished:?}"
    );
    // ...and including it brings it back.
    send(&mut ws, 5, Request::IncludeFolder { path: cache }).await;
    assert_eq!(response(&mut ws, 5).await, Response::ScanStarted);
    let finished = event(&mut ws, scanned).await;
    assert!(
        matches!(finished, Event::ScanFinished { added: 2, .. }),
        "{finished:?}"
    );
}

/// Wait until `file` contains `text`.
async fn wait_for_text(file: &std::path::Path, text: &str) {
    for _ in 0..200 {
        if std::fs::read_to_string(file).is_ok_and(|x| x.contains(text)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "{} never said {text}: {:?}",
        file.display(),
        std::fs::read_to_string(file)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sidecars_are_written_beside_photos_on_a_computer_that_allows_it() {
    let tmp = tempfile::tempdir().unwrap();
    let catalog = tmp.path().join("catalog.sqlite");
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start_with(&catalog, |s| s.set_write_xmp(true)).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &token).await;

    let laptop = tmp.path().join("laptop");
    let pictures = laptop.join("Pictures");
    write_jpeg(&pictures.join("a.jpg"), 1);
    let (id, agent) = paired_agent_task(addr, &mut ws, &laptop, &pictures).await;
    let add = Request::AddAgentFolder {
        agent: id,
        path: pictures.canonicalize().unwrap().display().to_string(),
    };
    send(&mut ws, 1, add).await;
    response(&mut ws, 1).await;
    event(&mut ws, |e| matches!(e, Event::ScanFinished { .. })).await;
    let grid = Request::Grid {
        filter: Default::default(),
    };
    send(&mut ws, 2, grid).await;
    let Response::Grid { items } = response(&mut ws, 2).await else {
        panic!()
    };
    let photo = items[0].id;
    let rate = |rating| Request::SetRating {
        ids: vec![photo],
        rating,
    };
    let sidecar = pictures.join("a.xmp");

    // Not allowed there: nothing is written, but the change is remembered.
    send(&mut ws, 3, rate(3)).await;
    response(&mut ws, 3).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!sidecar.exists());

    // Allowed: the next change writes what's waiting, at once.
    let config_path = laptop.join("agent.json");
    let mut config = Config::load(&config_path).unwrap();
    config.write_xmp = true;
    config.save(&config_path).unwrap();
    send(&mut ws, 4, rate(4)).await;
    response(&mut ws, 4).await;
    wait_for_text(&sidecar, "xmp:Rating=\"4\"").await;

    // Rated while the computer is away: written when it's back.
    agent.abort();
    let _ = agent.await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    send(&mut ws, 5, rate(5)).await;
    response(&mut ws, 5).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        std::fs::read_to_string(&sidecar)
            .unwrap()
            .contains("xmp:Rating=\"4\"")
    );
    tokio::spawn(async move { safelight_agent::run(&config_path).await });
    wait_for_text(&sidecar, "xmp:Rating=\"5\"").await;
}
