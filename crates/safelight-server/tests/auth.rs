//! Authentication: first-run setup, login, sessions, logout, and what's protected.

mod common;

use common::*;
use safelight_protocol::{PROTOCOL_VERSION, Request, Response, ServerMessage};

fn fresh_catalog() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("Pictures");
    write_jpeg(&lib.join("a.jpg"), 1);
    let catalog = tmp.path().join("catalog.sqlite");
    safelight_catalog::Catalog::open(&catalog)
        .unwrap()
        .scan(&lib, &Default::default(), &mut |_| {})
        .unwrap();
    (tmp, catalog)
}

#[tokio::test(flavor = "multi_thread")]
async fn first_run_setup_login_and_logout() {
    let (_tmp, catalog) = fresh_catalog();
    let addr = start(&catalog).await;

    // Before any account exists: the app shell is public, data is not.
    let status = http(addr, "GET", "/auth/status", &[], "").await;
    assert_eq!(status.status, 200);
    assert!(
        status.body.contains(r#""setup_required":true"#)
            && status.body.contains(r#""setup_allowed":true"#)
    );
    assert_eq!(http(addr, "GET", "/", &[], "").await.status, 200);
    assert_eq!(
        http(addr, "GET", "/preview/1/512", &[], "").await.status,
        401
    );
    assert_eq!(try_connect(addr, None, None).await.err(), Some(401));

    // Setup is refused through a proxy (even one on this machine), cross-site, or with a weak password.
    let good = creds("matt", "correct horse battery");
    let proxied = http(
        addr,
        "POST",
        "/auth/setup",
        &[("X-Forwarded-For", "203.0.113.7")],
        &good,
    )
    .await;
    assert_eq!(proxied.status, 403);
    assert!(
        http(
            addr,
            "GET",
            "/auth/status",
            &[("X-Forwarded-For", "203.0.113.7")],
            ""
        )
        .await
        .body
        .contains(r#""setup_allowed":false"#)
    );
    let cross_site = http(
        addr,
        "POST",
        "/auth/setup",
        &[("Origin", "https://evil.example")],
        &good,
    )
    .await;
    assert_eq!(cross_site.status, 403);
    assert_eq!(
        http(addr, "POST", "/auth/setup", &[], &creds("matt", "short"))
            .await
            .status,
        400
    );
    assert_eq!(
        http(
            addr,
            "POST",
            "/auth/setup",
            &[],
            &creds("bad name", "long enough pw")
        )
        .await
        .status,
        400
    );

    // Real setup creates the account and signs in.
    let setup = http(addr, "POST", "/auth/setup", &[], &good).await;
    assert_eq!(setup.status, 200, "{}", setup.body);
    let token = setup.session_cookie().unwrap();
    let set_cookie = setup.header("set-cookie").unwrap();
    for attr in ["HttpOnly", "SameSite=Lax", "Path=/", "Max-Age=2592000"] {
        assert!(
            set_cookie.contains(attr),
            "cookie missing {attr}: {set_cookie}"
        );
    }
    assert!(!set_cookie.contains("Secure"), "plain http on localhost");
    assert_eq!(
        http(
            addr,
            "POST",
            "/auth/setup",
            &[],
            &creds("eve", "another password")
        )
        .await
        .status,
        409
    );

    let me = http(
        addr,
        "GET",
        "/auth/status",
        &[("Cookie", &cookie(&token))],
        "",
    )
    .await;
    assert!(
        me.body.contains(r#""authenticated":true"#) && me.body.contains(r#""username":"matt""#)
    );
    assert!(me.body.contains(r#""setup_required":false"#));
    assert_eq!(
        http(
            addr,
            "GET",
            "/preview/1/512",
            &[("Cookie", &cookie(&token))],
            ""
        )
        .await
        .status,
        200
    );

    // Login: case-insensitive username, generic error for wrong password and unknown user.
    let second = login(addr, "MATT", "correct horse battery").await;
    assert_ne!(second, token);
    let wrong = http(
        addr,
        "POST",
        "/auth/login",
        &[],
        &creds("matt", "wrong password"),
    )
    .await;
    let unknown = http(
        addr,
        "POST",
        "/auth/login",
        &[],
        &creds("nobody", "wrong password"),
    )
    .await;
    assert_eq!((wrong.status, unknown.status), (401, 401));
    assert_eq!(
        wrong.body, unknown.body,
        "don't reveal which usernames exist"
    );
    assert!(wrong.session_cookie().is_none());

    // Behind an HTTPS proxy the cookie is marked Secure.
    let https = http(
        addr,
        "POST",
        "/auth/login",
        &[("X-Forwarded-Proto", "https")],
        &good,
    )
    .await;
    assert!(https.header("set-cookie").unwrap().contains("Secure"));

    // WebSocket: valid session works; cross-site handshake refused even with the cookie.
    assert_eq!(
        try_connect(addr, Some(&token), Some("https://evil.example"))
            .await
            .err(),
        Some(403)
    );
    let mut ws = connect(addr, &token).await;
    send(
        &mut ws,
        1,
        Request::Hello {
            protocol: PROTOCOL_VERSION,
        },
    )
    .await;
    assert!(matches!(
        response(&mut ws, 1).await,
        Response::Welcome { .. }
    ));

    // Logout revokes immediately: HTTP, new sockets, and the already-open socket.
    let out = http(
        addr,
        "POST",
        "/auth/logout",
        &[("Cookie", &cookie(&token))],
        "",
    )
    .await;
    assert_eq!(out.status, 204);
    assert!(out.header("set-cookie").unwrap().contains("Max-Age=0"));
    assert_eq!(
        http(
            addr,
            "GET",
            "/preview/1/512",
            &[("Cookie", &cookie(&token))],
            ""
        )
        .await
        .status,
        401
    );
    assert_eq!(try_connect(addr, Some(&token), None).await.err(), Some(401));
    send(&mut ws, 2, Request::Sidebar).await;
    match next_or_close(&mut ws).await {
        Some(ServerMessage::Response {
            id: 2,
            body: Err(e),
        }) => assert!(e.contains("unauthorized"), "{e}"),
        other => panic!("expected an unauthorized response, got {other:?}"),
    }
    assert!(
        next_or_close(&mut ws).await.is_none(),
        "server hangs up after revocation"
    );

    // Other sessions are unaffected.
    assert_eq!(
        http(
            addr,
            "GET",
            "/preview/1/512",
            &[("Cookie", &cookie(&second))],
            ""
        )
        .await
        .status,
        200
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_failures_lock_out_the_address() {
    let (_tmp, catalog) = fresh_catalog();
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    for _ in 0..5 {
        assert_eq!(
            http(addr, "POST", "/auth/login", &[], &creds("matt", "guess"))
                .await
                .status,
            401
        );
    }
    let locked = http(
        addr,
        "POST",
        "/auth/login",
        &[],
        &creds("matt", "correct horse battery"),
    )
    .await;
    assert_eq!(
        locked.status, 429,
        "even the right password is refused while locked out"
    );
    assert!(locked.header("retry-after").is_some());
    assert!(locked.body.contains("Too many failed attempts"));
}

#[tokio::test(flavor = "multi_thread")]
async fn setup_is_closed_once_an_account_exists() {
    let (_tmp, catalog) = fresh_catalog();
    add_user(&catalog, "matt", "correct horse battery");
    let addr = start(&catalog).await;
    let status = http(addr, "GET", "/auth/status", &[], "").await;
    assert!(
        status.body.contains(r#""setup_required":false"#)
            && status.body.contains(r#""authenticated":false"#)
    );
    assert_eq!(
        http(
            addr,
            "POST",
            "/auth/setup",
            &[],
            &creds("eve", "another password")
        )
        .await
        .status,
        409
    );
}

/// The desktop app signs its window in with its secret: from this machine, with the
/// right secret, as the library's first account; never otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn desktop_sign_in_needs_the_secret_and_this_machine() {
    let (_tmp, catalog) = fresh_catalog();
    add_user(&catalog, "first", "correct horse battery");
    add_user(&catalog, "second", "correct horse battery");
    let secret = "0123456789abcdef0123456789abcdef-desktop";
    let addr = start_with(&catalog, |s| s.set_local_token(Some(secret))).await;
    let ok = http(addr, "GET", &format!("/auth/local?token={secret}"), &[], "").await;
    assert_eq!(ok.status, 303);
    assert_eq!(ok.header("location").as_deref(), Some("/"));
    let session = ok.session_cookie().expect("signed in");
    let who = http(
        addr,
        "GET",
        "/auth/status",
        &[("Cookie", &cookie(&session))],
        "",
    )
    .await;
    assert!(who.body.contains(r#""username":"first""#), "{}", who.body);
    for (path, headers) in [
        ("/auth/local?token=wrong-0123456789abcdef0123456789", vec![]),
        ("/auth/local", vec![]),
        (
            &*format!("/auth/local?token={secret}"),
            vec![("X-Forwarded-For", "203.0.113.7")],
        ),
    ] {
        let r = http(addr, "GET", path, &headers, "").await;
        assert_eq!(r.status, 403, "{path} {headers:?}");
        assert!(r.session_cookie().is_none());
    }
    // A server without a secret has no such sign-in.
    let plain = start(&catalog).await;
    assert_eq!(
        http(
            plain,
            "GET",
            &format!("/auth/local?token={secret}"),
            &[],
            ""
        )
        .await
        .status,
        403
    );
}

/// A server built with the web app serves it from the binary: its files with their
/// types, and the page for any app route.
#[tokio::test(flavor = "multi_thread")]
async fn built_in_web_app_is_served() {
    if !safelight_server::embedded_web() {
        eprintln!("web app not built into this server: skipping");
        return;
    }
    let (_tmp, catalog) = fresh_catalog();
    let addr = start(&catalog).await;
    let page = http(addr, "GET", "/", &[], "").await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("<title>Safelight</title>"));
    let deep = http(addr, "GET", "/some/app/route", &[], "").await;
    assert!(deep.body.contains("<title>Safelight</title>"));
    let manifest = http(addr, "GET", "/manifest.webmanifest", &[], "").await;
    assert_eq!(
        manifest.header("content-type").as_deref(),
        Some("application/manifest+json")
    );
    assert_eq!(
        manifest.header("cache-control").as_deref(),
        Some("no-cache")
    );
}

/// A view-only account looks but can't change anything; an account sees its devices
/// and can sign the others out.
#[tokio::test(flavor = "multi_thread")]
async fn viewers_and_devices() {
    let (_tmp, catalog) = fresh_catalog();
    add_user(&catalog, "matt", "correct horse battery");
    add_user(&catalog, "guest", "correct horse battery");
    assert!(
        safelight_catalog::Catalog::open(&catalog)
            .unwrap()
            .set_viewer("guest", true)
            .unwrap()
    );
    let addr = start(&catalog).await;

    let guest = login(addr, "guest", "correct horse battery").await;
    let mut ws = connect(addr, &guest).await;
    send(
        &mut ws,
        1,
        Request::Grid {
            filter: Default::default(),
        },
    )
    .await;
    let Response::Grid { items } = response(&mut ws, 1).await else {
        panic!("a grid")
    };
    send(
        &mut ws,
        2,
        Request::SetRating {
            ids: vec![items[0].id],
            rating: 5,
        },
    )
    .await;
    let refused = loop {
        if let ServerMessage::Response { id: 2, body } = next(&mut ws).await {
            break body;
        }
    };
    assert!(refused.unwrap_err().contains("view"));

    // Two devices for matt; from one, the other is signed out.
    let laptop = login(addr, "matt", "correct horse battery").await;
    let phone = login(addr, "matt", "correct horse battery").await;
    let mut ws = connect(addr, &laptop).await;
    send(&mut ws, 3, Request::Sessions).await;
    let Response::Sessions(list) = response(&mut ws, 3).await else {
        panic!("sessions")
    };
    assert_eq!(list.len(), 2);
    assert_eq!(list.iter().filter(|d| d.current).count(), 1);
    send(&mut ws, 4, Request::SignOutOthers).await;
    assert_eq!(response(&mut ws, 4).await, Response::Changed { count: 1 });
    assert_eq!(try_connect(addr, Some(&phone), None).await.err(), Some(401));
    assert!(try_connect(addr, Some(&laptop), None).await.is_ok());
}
