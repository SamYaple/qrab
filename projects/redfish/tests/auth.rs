//! Authentication: local accounts, HTTP Basic and Redfish sessions.
use support::*;

mod support;

#[tokio::test]
async fn optional_public_discovery_never_downgrades_bad_credentials() {
    let mut fixture = fixture();
    let auth = Arc::try_unwrap(fixture.app.auth).ok().unwrap();
    fixture.app.auth = Arc::new(auth.with_public_discovery(true));
    for path in ["/redfish", "/redfish/v1", "/redfish/v1/"] {
        let (status, _, value) = call(&fixture.app, "GET", path, None, "").await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(value.get("UUID").is_none());
        assert!(!value.to_string().contains(STATE_ID));
        assert_eq!(
            call(&fixture.app, "GET", path, Some("bad"), "").await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        call(&fixture.app, "GET", "/redfish/v1/Systems/1", None, "")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let admin = login(&fixture.app, ADMIN).await;
    let (_, _, root) = call(&fixture.app, "GET", "/redfish/v1/", Some(&admin), "").await;
    assert_eq!(root["UUID"], STATE_ID);
    assert_eq!(
        root["Links"]["Sessions"]["@odata.id"],
        "/redfish/v1/SessionService/Sessions"
    );
}

#[tokio::test]
async fn revoked_session_closes_an_already_admitted_idle_event_stream() {
    let fixture = fixture();
    let (token, location) = session(&fixture.app, VIEWER).await;
    let (token, location) = (token.as_str(), location.as_str());
    let response = qrab_redfish::router(fixture.app.clone())
        .oneshot(
            Request::builder()
                .uri("/redfish/v1/EventService/SSE")
                .header("x-auth-token", token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Begin polling before revocation, so this checks ongoing authorization.
    let reader = tokio::spawn(async move {
        axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        session_call(&fixture.app, "DELETE", location, token)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    tokio::time::timeout(Duration::from_secs(3), reader)
        .await
        .expect("revoked idle SSE must close promptly")
        .unwrap();
    assert_eq!(fixture.app.streams.available(), 2);
}

#[tokio::test]
async fn protocol_discovery_and_negotiation_are_explicit_and_auth_stays_required() {
    let mut fixture = fixture();
    write_status(&fixture.config, "running", "running");
    let auth = Arc::try_unwrap(fixture.app.auth).ok().unwrap();
    fixture.app.auth = Arc::new(auth.with_public_discovery(true));
    for path in ["/redfish/v1/AccountService", "/redfish/v1/SessionService"] {
        assert_eq!(
            call(&fixture.app, "GET", path, None, "").await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    let (_, headers, root) = call(&fixture.app, "GET", "/redfish/v1/", None, "").await;
    assert_eq!(headers["allow"], "GET, HEAD");
    assert_eq!(
        headers["link"],
        "<https://redfish.dmtf.org/schemas/v1/ServiceRoot.v1_17_0.json>; rel=describedby"
    );
    assert_eq!(
        root["Links"]["Sessions"]["@odata.id"],
        "/redfish/v1/SessionService/Sessions"
    );
    let admin = login(&fixture.app, ADMIN).await;
    let (_, headers, _) = call(
        &fixture.app,
        "GET",
        "/redfish/v1/Systems/1",
        Some(&admin),
        "",
    )
    .await;
    assert_eq!(headers["allow"], "GET, HEAD, PATCH");
    let response = qrab_redfish::router(fixture.app.clone())
        .oneshot(
            Request::builder()
                .uri("/redfish/v1/")
                .header("odata-version", "4.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(response.headers()["odata-version"], "4.0");
    let response = qrab_redfish::router(fixture.app.clone())
        .oneshot(
            Request::builder()
                .uri("/redfish/v1/$metadata")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/xml")
    );
    let xml = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(
        std::str::from_utf8(&xml)
            .unwrap()
            .contains("ServiceRoot.v1_17_0.ServiceRoot")
    );
    let (status, _, odata) = call(&fixture.app, "GET", "/redfish/v1/odata", None, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!odata.to_string().contains(STATE_ID));
    assert_eq!(
        call(
            &fixture.app,
            "GET",
            "/redfish/v1/$metadata",
            Some("invalid"),
            ""
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn malformed_session_creation_is_redfish_json_and_alias_uses_same_validation() {
    let fixture = fixture();
    for path in [
        qrab_redfish::sessions::COLLECTION,
        "/redfish/v1/SessionService/Sessions/Members",
    ] {
        let (status, _, error) = call(&fixture.app, "POST", path, None, "{}").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            error["error"]["code"]
                .as_str()
                .unwrap()
                .starts_with("Base.")
        );
        let (status, _, error) = call(
            &fixture.app,
            "POST",
            path,
            None,
            r#"{"UserName":"absent","Password":"wrong"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(!error.to_string().contains("wrong"));
    }
}

#[tokio::test]
async fn local_sessions_carry_the_accounts_roles_are_revocable_and_never_escape_in_json() {
    let fixture = fixture();
    write_status(&fixture.config, "running", "running");
    let mut sessions = Vec::new();
    for (user, role) in [(ADMIN, "Administrator"), (VIEWER, "ReadOnly")] {
        let body = json!({"UserName": user, "Password": PASSWORD}).to_string();
        let (status, headers, view) = call(
            &fixture.app,
            "POST",
            qrab_redfish::sessions::COLLECTION,
            None,
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
        let token = headers["x-auth-token"].to_str().unwrap().to_owned();
        let location = headers["location"].to_str().unwrap().to_owned();
        assert!(!view.to_string().contains(&token));
        assert!(!view.to_string().contains(PASSWORD));
        assert!(!location.contains(&token));
        assert_eq!(view["UserName"], user);
        assert_eq!(view["Roles"], json!([role]));
        assert_eq!(view["@odata.id"], location);
        let (status, again) = session_call(&fixture.app, "GET", &location, &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["Roles"], json!([role]));
        sessions.push((token, location));
    }
    let (admin, admin_location) = &sessions[0];
    let (viewer, viewer_location) = &sessions[1];
    assert_eq!(
        session_call(&fixture.app, "POST", RESET, viewer).await.0,
        StatusCode::FORBIDDEN
    );
    // A viewer sees and ends only its own session; an admin sees both.
    let (_, listed) = session_call(
        &fixture.app,
        "GET",
        qrab_redfish::sessions::COLLECTION,
        viewer,
    )
    .await;
    assert_eq!(listed["Members"], json!([{"@odata.id": viewer_location}]));
    let (_, listed) = session_call(
        &fixture.app,
        "GET",
        qrab_redfish::sessions::COLLECTION,
        admin,
    )
    .await;
    assert_eq!(listed["Members@odata.count"], 2);
    assert_eq!(
        session_call(&fixture.app, "DELETE", admin_location, viewer)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        session_call(&fixture.app, "DELETE", viewer_location, viewer)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        session_call(&fixture.app, "GET", SYSTEM_PATH, viewer)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        session_call(&fixture.app, "GET", SYSTEM_PATH, admin)
            .await
            .0,
        StatusCode::OK
    );
    // A session token and Basic credentials together are refused.
    let mixed = qrab_redfish::router(fixture.app.clone())
        .oneshot(
            Request::builder()
                .uri(SYSTEM_PATH)
                .header("x-auth-token", admin)
                .header("authorization", basic(ADMIN, PASSWORD))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mixed.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn wrong_or_unknown_passwords_get_401_with_a_basic_challenge() {
    let fixture = fixture();
    for (user, password) in [
        (ADMIN, "wrong"),
        ("nobody", PASSWORD),
        (ADMIN, ""),
        ("", PASSWORD),
    ] {
        let body = json!({"UserName": user, "Password": password}).to_string();
        let (status, headers, error) = call(
            &fixture.app,
            "POST",
            qrab_redfish::sessions::COLLECTION,
            None,
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{user}");
        assert!(headers.get("x-auth-token").is_none());
        assert!(!error.to_string().contains("wrong"));
        assert_error(&error, "NoValidSession");
        let (status, headers, _) =
            basic_call(&fixture.app, "GET", SYSTEM_PATH, user, password, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{user}");
        let challenges: Vec<_> = headers.get_all("www-authenticate").iter().collect();
        assert!(
            challenges.iter().any(|v| v
                .to_str()
                .unwrap()
                .starts_with("Basic realm=\"qrab-redfish\"")),
            "{challenges:?}"
        );
    }
    // A session login names the same account in a Basic header, if any.
    let response = qrab_redfish::router(fixture.app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(qrab_redfish::sessions::COLLECTION)
                .header("content-type", "application/json")
                .header("authorization", basic(VIEWER, PASSWORD))
                .body(Body::from(
                    json!({"UserName": ADMIN, "Password": PASSWORD}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().get("x-auth-token").is_none());
}

#[tokio::test]
async fn basic_credentials_read_and_act_for_native_clients_only() {
    let fixture = fixture();
    write_status(&fixture.config, "running", "running");
    let (status, _, system) =
        basic_call(&fixture.app, "GET", SYSTEM_PATH, VIEWER, PASSWORD, &[]).await;
    assert_eq!(status, StatusCode::OK, "{system}");
    let (_, _, accounts) = basic_call(
        &fixture.app,
        "GET",
        "/redfish/v1/AccountService",
        VIEWER,
        PASSWORD,
        &[],
    )
    .await;
    assert_eq!(accounts["HTTPBasicAuth"], "Enabled");
    // Browsers send Basic credentials by themselves: no changes with them.
    for browser in [
        ("origin", "https://elsewhere.example"),
        ("sec-fetch-site", "cross-site"),
    ] {
        let (status, _, _) = basic_call(
            &fixture.app,
            "POST",
            RESET,
            ADMIN,
            PASSWORD,
            &[("content-type", "application/json"), browser],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{browser:?}");
    }
    // Password-authenticated changes are JSON.
    let (status, _, _) = basic_call(
        &fixture.app,
        "POST",
        RESET,
        ADMIN,
        PASSWORD,
        &[("content-type", "text/plain")],
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let (status, _, body) = basic_call(
        &fixture.app,
        "POST",
        RESET,
        VIEWER,
        PASSWORD,
        &[("content-type", "application/json")],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// A password check beyond the two that run at once waits for its turn.
#[tokio::test]
async fn concurrent_right_passwords_wait_for_a_check_slot() {
    let fixture = fixture();
    let reads = (0..3).map(|_| {
        basic_call(
            &fixture.app,
            "GET",
            "/redfish/v1/Systems",
            VIEWER,
            PASSWORD,
            &[],
        )
    });
    for (status, _, body) in futures_util::future::join_all(reads).await {
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

/// Beyond the eight checks that may run or wait at once, Redfish answers 503
/// with Retry-After and no challenge: it checked nothing, so it must not look
/// like a wrong password.
#[tokio::test]
async fn password_checks_beyond_the_queue_get_503_with_retry_after() {
    let fixture = fixture();
    let reads = (0..12).map(|_| {
        basic_call(
            &fixture.app,
            "GET",
            "/redfish/v1/Systems",
            VIEWER,
            PASSWORD,
            &[],
        )
    });
    let mut refused = 0;
    for (status, headers, body) in futures_util::future::join_all(reads).await {
        if status == StatusCode::OK {
            continue;
        }
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_error(&body, "ServiceTemporarilyUnavailable");
        assert!(headers.get("retry-after").is_some(), "{headers:?}");
        assert!(headers.get("www-authenticate").is_none(), "{headers:?}");
        refused += 1;
    }
    assert!(refused >= 4, "{refused} of 12 refused");
}

/// An answer that needs no body (here a 405) still reads it, so the
/// connection stays usable when the body arrives after its headers, as it
/// does through a TLS reverse proxy.
#[tokio::test]
async fn a_body_after_its_headers_leaves_the_connection_usable() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One response's status line, read through to the end of its body.
    async fn response(stream: &mut tokio::net::TcpStream) -> Option<String> {
        let mut data = Vec::new();
        let end = loop {
            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            let mut chunk = [0; 1024];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => data.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map_or(0, |value| value.trim().parse().unwrap());
        while data.len() < end + length {
            let mut chunk = [0; 1024];
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            data.extend_from_slice(&chunk[..n]);
        }
        head.lines().next().map(str::to_owned)
    }

    let fixture = fixture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = qrab_redfish::router(fixture.app.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let head = |method: &str| {
        format!(
            "{method} /redfish/v1/ HTTP/1.1\r\nHost: localhost\r\n\
             Content-Type: application/json\r\nContent-Length: 2\r\n\r\n"
        )
    };
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(head("PATCH").as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    stream.write_all(b"{}").await.unwrap();
    assert_eq!(
        response(&mut stream).await.as_deref(),
        Some("http/1.1 405 method not allowed")
    );
    stream
        .write_all(format!("{}{{}}", head("POST")).as_bytes())
        .await
        .unwrap();
    assert_eq!(
        response(&mut stream).await.as_deref(),
        Some("http/1.1 405 method not allowed"),
        "the connection closed after the first answer"
    );
    server.abort();
}

/// One account may hold only its share of the sessions; the other accounts
/// keep theirs.
#[tokio::test]
async fn one_account_holds_at_most_its_share_of_sessions() {
    let fixture = fixture();
    let app = &fixture.app;
    // One sign-in at a time: a password check that waits for a slot gets 503
    // if the checks ahead of it take too long, as they can on a busy machine.
    let mut held = Vec::new();
    for _ in 0..qrab_redfish::sessions::ACCOUNT_CAPACITY {
        held.push(session(app, VIEWER).await);
    }
    let body = json!({"UserName": VIEWER, "Password": PASSWORD}).to_string();
    let path = "/redfish/v1/SessionService/Sessions";
    let (status, _, refused) = call(app, "POST", path, None, &body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{refused}");
    assert_error(&refused, "ServiceTemporarilyUnavailable");
    login(app, ADMIN).await;
    // Ending one of its sessions frees its place.
    let (token, location) = held.pop().unwrap();
    let (status, _) = session_call(app, "DELETE", &location, &token).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    login(app, VIEWER).await;
}
