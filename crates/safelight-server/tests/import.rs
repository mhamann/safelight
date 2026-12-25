//! Importing a "card" through the WebSocket API, as the web app's Import dialog does.

mod common;

use common::*;
use safelight_protocol::{Event, Request, Response, ServerMessage};

#[tokio::test(flavor = "multi_thread")]
async fn browse_plan_and_import_a_card() {
    let tmp = tempfile::tempdir().unwrap();
    let library = tmp.path().join("Pictures");
    write_jpeg(&library.join("2024/old.jpg"), 1);
    let card = tmp.path().join("EOS_DIGITAL");
    write_jpeg(&card.join("DCIM/100CANON/IMG_0001.JPG"), 2);
    write_jpeg(&card.join("DCIM/100CANON/IMG_0002.JPG"), 3);
    write_jpeg(&card.join("DCIM/100CANON/IMG_0003.JPG"), 1); // same as old.jpg

    let catalog = tmp.path().join("catalog.sqlite");
    safelight_catalog::Catalog::open(&catalog)
        .unwrap()
        .scan(&library, &Default::default(), &mut |_| {})
        .unwrap();
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let token = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &token).await;

    // Browsing the parent folder flags the card.
    let parent = tmp.path().canonicalize().unwrap().display().to_string();
    send(
        &mut ws,
        1,
        Request::Browse {
            path: Some(parent),
            agent: None,
        },
    )
    .await;
    let Response::Directory(listing) = response(&mut ws, 1).await else {
        panic!()
    };
    let card_entry = listing
        .entries
        .iter()
        .find(|e| e.name == "EOS_DIGITAL")
        .unwrap();
    assert!(card_entry.is_card);
    assert!(
        listing
            .entries
            .iter()
            .any(|e| e.name == "Pictures" && e.is_library)
    );

    let library = library.canonicalize().unwrap().display().to_string();
    let card = card_entry.path.clone();

    // Destinations outside a library are refused.
    send(
        &mut ws,
        2,
        Request::Import {
            source: card.clone(),
            destination: "/tmp".into(),
            convert_to_dng: false,
            agent: None,
        },
    )
    .await;
    match next(&mut ws).await {
        ServerMessage::Response {
            id: 2,
            body: Err(e),
        } => assert!(e.contains("not inside"), "{e}"),
        other => panic!("{other:?}"),
    }

    // What's there, before importing anything.
    let look = Request::LookInto {
        path: card.clone(),
        agent: None,
    };
    send(&mut ws, 3, look).await;
    let Response::Look(look) = response(&mut ws, 3).await else {
        panic!()
    };
    assert_eq!(look.files.len(), 3);
    assert_eq!(look.files.iter().filter(|f| f.new).count(), 2);
    let url = safelight_protocol::source_picture_url(&card, &look.files[0].path, None);
    assert_eq!(
        get_raw(addr, &url, &[("Cookie", &cookie(&token))]).await.0,
        200
    );
    assert_eq!(get_raw(addr, &url, &[("Cookie", &cookie(""))]).await.0, 401);

    let import = Request::Import {
        source: card.clone(),
        destination: library.clone(),
        convert_to_dng: true,
        agent: None,
    };

    // Real import runs in the background and reports via events.
    send(&mut ws, 4, import.clone()).await;
    assert_eq!(response(&mut ws, 4).await, Response::ImportStarted);
    let done = event(&mut ws, |e| matches!(e, Event::ImportFinished { .. })).await;
    assert!(
        matches!(
            done,
            Event::ImportFinished {
                imported: 2,
                already_in_library: 1,
                failed: 0,
                error: None,
                ..
            }
        ),
        "{done:?}"
    );
    event(&mut ws, |e| *e == Event::LibraryChanged).await;

    send(&mut ws, 5, Request::Sidebar).await;
    let Response::Sidebar(sidebar) = response(&mut ws, 5).await else {
        panic!()
    };
    assert_eq!(sidebar.total, 3);
    assert_eq!(sidebar.roots, std::slice::from_ref(&library));

    // Importing the same card again changes nothing.
    send(&mut ws, 6, import).await;
    response(&mut ws, 6).await;
    let again = event(&mut ws, |e| matches!(e, Event::ImportFinished { .. })).await;
    assert!(
        matches!(
            again,
            Event::ImportFinished {
                imported: 0,
                already_in_library: 3,
                ..
            }
        ),
        "{again:?}"
    );
}
