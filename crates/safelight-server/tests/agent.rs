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
            safelight_agent::pair(&server, "Studio PC", move |code, expires| {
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
