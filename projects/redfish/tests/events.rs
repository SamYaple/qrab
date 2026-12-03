//! The event stream (SSE) and its resume cursors.
use support::*;

mod support;

#[tokio::test]
async fn event_stream_delivers_redfish_events() {
    use futures_util::StreamExt;
    let fixture = fixture();
    record(
        &fixture,
        "RESET",
        json!({"guest":false,"reason":"host-qmp-system-reset"}),
    );
    let mut body = open_stream(&fixture.app, Some("0")).await;
    let first = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
    assert!(
        first.contains(&format!("id: {}\n", sse_id(&fixture, 1))),
        "{first}"
    );
    let data: Value = serde_json::from_str(
        first
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap(),
    )
    .unwrap();
    assert!(
        data["@odata.type"]
            .as_str()
            .unwrap()
            .starts_with("#Event.v1_")
    );
    assert_eq!(data["Events"][0]["Message"], "RESET");
    assert_eq!(
        data["Events"][0]["OriginOfCondition"]["@odata.id"],
        SYSTEM_PATH
    );
}

#[tokio::test]
async fn an_evicted_resume_cursor_gets_one_gap_event_before_the_replay() {
    let fixture = fixture();
    let total = manager::pod::EVENT_CAPACITY as u64 + 10;
    for _ in 0..total {
        record(&fixture, "STOP", json!({}));
    }
    // Events 1..=10 are evicted; a client that last saw #3 missed #4..=#10.
    let mut body = open_stream(&fixture.app, Some("3")).await;
    let frames = frames_until(&mut body, &sse_id(&fixture, 12)).await;
    assert_eq!(frames.len(), 3, "{frames:?}");
    let (id, gap) = &frames[0];
    // No SSE id: the client's Last-Event-ID stays the last QMP sequence it saw.
    assert!(id.is_none());
    assert_eq!(gap["@odata.type"], "#Event.v1_10_0.Event");
    let record_ = &gap["Events"][0];
    assert_eq!(record_["MessageId"], qrab_redfish::MISSED_MESSAGE);
    assert_eq!(record_["EventType"], "Other");
    assert_eq!(record_["Severity"], "Warning");
    assert_eq!(record_["MessageArgs"], json!(["7", "3"]));
    assert_eq!(
        record_["OriginOfCondition"]["@odata.id"],
        "/redfish/v1/Managers/1/LogServices/Events"
    );
    assert_eq!(
        record_["Oem"]["Qrab"],
        json!({"@odata.type":"#QrabEventGap.v1_0_0.QrabEventGap","Reason":"Evicted",
            "MissedEvents":7,"After":3,"OldestAvailableSequence":11})
    );
    // The gap precedes the replay of what the history still holds.
    let replay: Vec<_> = frames[1..].iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(
        replay,
        [Some(sse_id(&fixture, 11)), Some(sse_id(&fixture, 12))]
    );
    assert!(
        frames[1..]
            .iter()
            .all(|(_, data)| message_id(data) == "Qrab.1.0.QmpEvent")
    );

    // A cursor still inside the history replays without a gap.
    let mut body = open_stream(&fixture.app, Some(&(total - 2).to_string())).await;
    let frames = frames_until(&mut body, &sse_id(&fixture, total)).await;
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert!(frames.iter().all(|(id, _)| id.is_some()));
}

#[tokio::test]
async fn a_resume_cursor_from_an_earlier_manager_numbering_gets_one_gap_then_the_whole_replay() {
    let fixture = fixture();
    for _ in 0..3 {
        record(&fixture, "STOP", json!({}));
    }
    // #500 was numbered by a manager instance that has since restarted, so
    // the client has seen none of the current #1..=#3.
    let mut body = open_stream(&fixture.app, Some("500")).await;
    let frames = frames_until(&mut body, &sse_id(&fixture, 3)).await;
    assert_eq!(frames.len(), 4, "{frames:?}");
    let (id, gap) = &frames[0];
    assert!(id.is_none());
    let record_ = &gap["Events"][0];
    assert_eq!(record_["MessageId"], qrab_redfish::MISSED_MESSAGE);
    assert_eq!(record_["Severity"], "Warning");
    assert_eq!(record_["MessageArgs"], json!(["unknown", "500"]));
    assert_eq!(
        record_["Oem"]["Qrab"],
        json!({"@odata.type":"#QrabEventGap.v1_0_0.QrabEventGap","Reason":"SequenceRestarted",
            "MissedEvents":null,"After":500,"OldestAvailableSequence":1})
    );
    let replay: Vec<_> = frames[1..].iter().map(|(id, _)| id.clone()).collect();
    let ids: Vec<_> = (1..=3).map(|seq| Some(sse_id(&fixture, seq))).collect();
    assert_eq!(replay, ids);
}

#[tokio::test]
async fn a_resume_cursor_of_another_epoch_gets_exactly_one_gap_even_below_the_latest() {
    let history = || {
        let fixture = fixture();
        for _ in 0..3 {
            record(&fixture, "STOP", json!({}));
        }
        fixture
    };
    // #2 of an earlier manager instance: its sequence is not above the newest
    // (#3), but its epoch names another numbering.
    for (uri, last) in [
        ("/redfish/v1/EventService/SSE", Some("earlier-instance.2")),
        (
            "/redfish/v1/EventService/SSE?after=earlier-instance.2",
            None,
        ),
    ] {
        let fixture = history();
        let response = open_stream_at(&fixture.app, uri, last).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let frames = frames_until(&mut body, &sse_id(&fixture, 3)).await;
        assert_eq!(frames.len(), 4, "{frames:?}");
        let (id, gap) = &frames[0];
        assert!(id.is_none());
        assert_eq!(
            gap["Events"][0]["Oem"]["Qrab"],
            json!({"@odata.type":"#QrabEventGap.v1_0_0.QrabEventGap","Reason":"SequenceRestarted",
                "MissedEvents":null,"After":2,"OldestAvailableSequence":1})
        );
        let ids: Vec<_> = frames[1..].iter().map(|(id, _)| id.clone()).collect();
        let expected: Vec<_> = (1..=3).map(|seq| Some(sse_id(&fixture, seq))).collect();
        assert_eq!(ids, expected);
        // Later events follow without another gap.
        record(&fixture, "RESUME", json!({}));
        let latest = fixture.app.control.events(None, 1).latest;
        let more = frames_until(&mut body, &sse_id(&fixture, latest)).await;
        assert!(
            more.iter()
                .all(|(_, data)| message_id(data) == "Qrab.1.0.QmpEvent"),
            "{more:?}"
        );
    }
    // The current epoch's #2 resumes without a gap.
    let fixture = history();
    let mut body = open_stream(&fixture.app, Some(&sse_id(&fixture, 2))).await;
    let frames = frames_until(&mut body, &sse_id(&fixture, 3)).await;
    let ids: Vec<_> = frames.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(ids, [Some(sse_id(&fixture, 3))], "{frames:?}");
}

#[tokio::test]
async fn event_ids_and_log_entries_carry_the_manager_epoch() {
    let fixture = fixture();
    let viewer_session = login(&fixture.app, VIEWER).await;
    record(&fixture, "STOP", json!({}));
    let epoch = fixture.app.control.events(None, 1).epoch.unwrap();
    let mut body = open_stream(&fixture.app, Some("0")).await;
    let frames = frames_until(&mut body, &sse_id(&fixture, 1)).await;
    let (id, data) = &frames[0];
    // The SSE id, the Event Id and the EventId are one value.
    assert_eq!(id.as_deref(), Some(sse_id(&fixture, 1).as_str()));
    assert_eq!(data["Id"], sse_id(&fixture, 1));
    assert_eq!(data["Events"][0]["EventId"], sse_id(&fixture, 1));
    assert_eq!(data["Events"][0]["Oem"]["Qrab"]["Epoch"], epoch);
    assert_eq!(data["Events"][0]["Oem"]["Qrab"]["Sequence"], 1);
    let (status, _, entries) = call(
        &fixture.app,
        "GET",
        "/redfish/v1/Managers/1/LogServices/Events/Entries",
        Some(&viewer_session),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entry = &entries["Members"][0];
    assert_eq!(entry["Id"], "1");
    assert_eq!(entry["Oem"]["Qrab"]["Epoch"], epoch);
    let (_, _, entry) = call(
        &fixture.app,
        "GET",
        "/redfish/v1/Managers/1/LogServices/Events/Entries/1",
        Some(&viewer_session),
        "",
    )
    .await;
    assert_eq!(entry["Oem"]["Qrab"]["Epoch"], epoch);
}

/// A VNC client's connection as QEMU reports it: the client's and the
/// server's addresses.
fn vnc_connected() -> Value {
    json!({
        "client": {"host": "198.51.100.7", "service": "50112", "family": "ipv4", "websocket": true},
        "server": {"host": "127.0.0.1", "service": "5900", "family": "ipv4", "websocket": false, "auth": "none"},
    })
}

/// Open the SSE stream with session `token`, resuming after `last`.
async fn open_stream_with(app: &AppState, token: &str, last: &str) -> axum::body::BodyDataStream {
    let request = Request::builder()
        .uri("/redfish/v1/EventService/SSE")
        .header("x-auth-token", token)
        .header("last-event-id", last)
        .body(Body::empty())
        .unwrap();
    let response = qrab_redfish::router(app.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().into_data_stream()
}

#[tokio::test]
async fn viewers_read_event_data_without_client_addresses() {
    let fixture = fixture();
    record(&fixture, "VNC_CONNECTED", vnc_connected());
    let reset = json!({"guest": false, "reason": "host-qmp-system-reset"});
    record(&fixture, "RESET", reset.clone());
    // Admins read the data as QEMU sent it; viewers without the addresses.
    for (user, vnc) in [(ADMIN, vnc_connected()), (VIEWER, json!({}))] {
        let token = login(&fixture.app, user).await;
        let (status, _, entries) = call(
            &fixture.app,
            "GET",
            "/redfish/v1/Managers/1/LogServices/Events/Entries",
            Some(&token),
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entries["Members"][0]["Oem"]["Qrab"]["Data"], vnc, "{user}");
        assert_eq!(
            entries["Members"][1]["Oem"]["Qrab"]["Data"], reset,
            "{user}"
        );
        let (status, _, entry) = call(
            &fixture.app,
            "GET",
            "/redfish/v1/Managers/1/LogServices/Events/Entries/1",
            Some(&token),
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(entry["Oem"]["Qrab"]["Data"], vnc, "{user}");
        let mut body = open_stream_with(&fixture.app, &token, "0").await;
        let frames = frames_until(&mut body, &sse_id(&fixture, 2)).await;
        let data = |seq| {
            let id = sse_id(&fixture, seq);
            let (_, event) = frames
                .iter()
                .find(|(frame, _)| frame.as_deref() == Some(id.as_str()))
                .unwrap();
            event["Events"][0]["Oem"]["Qrab"]["Data"].clone()
        };
        assert_eq!(data(1), vnc, "{user}");
        assert_eq!(data(2), reset, "{user}");
    }
}

#[tokio::test]
async fn the_after_query_resumes_like_last_event_id_and_the_header_wins() {
    let fixture = fixture();
    for _ in 0..3 {
        record(&fixture, "STOP", json!({}));
    }
    // A page that read the history up to #1 opens the stream after it.
    let response = open_stream_at(&fixture.app, "/redfish/v1/EventService/SSE?after=1", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let frames = frames_until(&mut body, &sse_id(&fixture, 3)).await;
    let ids: Vec<_> = frames.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(
        ids,
        [Some(sse_id(&fixture, 2)), Some(sse_id(&fixture, 3))],
        "{frames:?}"
    );
    drop(body);

    // A browser reconnect repeats the URL but names the newest id it received.
    let response = open_stream_at(
        &fixture.app,
        "/redfish/v1/EventService/SSE?after=0",
        Some("2"),
    )
    .await;
    let mut body = response.into_body().into_data_stream();
    let frames = frames_until(&mut body, &sse_id(&fixture, 3)).await;
    let ids: Vec<_> = frames.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(ids, [Some(sse_id(&fixture, 3))], "{frames:?}");
    drop(body);

    // The same with the epoch-qualified ids a browser actually holds.
    let uri = format!("/redfish/v1/EventService/SSE?after={}", sse_id(&fixture, 0));
    let response = open_stream_at(&fixture.app, &uri, Some(&sse_id(&fixture, 2))).await;
    let mut body = response.into_body().into_data_stream();
    let frames = frames_until(&mut body, &sse_id(&fixture, 3)).await;
    let ids: Vec<_> = frames.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(ids, [Some(sse_id(&fixture, 3))], "{frames:?}");
    drop(body);

    for query in [
        "after=x",
        "after=-1",
        "after=",
        "after=1&after=2",
        "after=.1",
        "after=abc.",
        "after=a%20b.1",
    ] {
        let uri = format!("/redfish/v1/EventService/SSE?{query}");
        let response = open_stream_at(&fixture.app, &uri, None).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        assert_error(
            &serde_json::from_slice(&bytes).unwrap(),
            "QueryParameterValueFormatError",
        );
    }
    assert_eq!(fixture.app.streams.available(), 2);
}

#[tokio::test]
async fn a_changed_qmp_dropped_counter_is_one_stream_event() {
    let fixture = fixture();
    let receiver = fixture.receiver.as_ref().unwrap();
    record(&fixture, "STOP", json!({}));
    let mut live = open_stream(&fixture.app, None).await;
    // Let the stream reach its idle wait before the counter changes.
    tokio::time::sleep(Duration::from_millis(50)).await;
    receiver.set_qmp_dropped(2);
    tokio::time::sleep(Duration::from_millis(50)).await;
    record(&fixture, "RESUME", json!({}));
    let frames = frames_until(&mut live, &sse_id(&fixture, 2)).await;
    assert_eq!(frames.len(), 2, "{frames:?}");
    let (id, notice) = &frames[0];
    assert!(id.is_none());
    assert_eq!(notice["@odata.type"], "#Event.v1_10_0.Event");
    let record_ = &notice["Events"][0];
    assert_eq!(record_["MessageId"], qrab_redfish::DROPPED_MESSAGE);
    assert_eq!(record_["Severity"], "Warning");
    assert_eq!(record_["MessageArgs"], json!(["2"]));
    assert_eq!(
        record_["Oem"]["Qrab"],
        json!({"@odata.type":"#QrabQmpDropped.v1_0_0.QrabQmpDropped","QmpDropped":2})
    );
    assert_eq!(frames[1].1["Events"][0]["Message"], "RESUME");

    // A new stream starts from the current nonzero total, sent once.
    drop(live);
    let mut fresh = open_stream(&fixture.app, Some("0")).await;
    let frames = frames_until(&mut fresh, &sse_id(&fixture, 2)).await;
    let notices: Vec<_> = frames
        .iter()
        .filter(|(_, data)| message_id(data) == qrab_redfish::DROPPED_MESSAGE)
        .collect();
    assert_eq!(notices.len(), 1, "{frames:?}");
    assert_eq!(notices[0].1["Events"][0]["Oem"]["Qrab"]["QmpDropped"], 2);
    assert_eq!(frames.len(), 3, "{frames:?}");
}

/// How long the sessions of [`short_sessions`] last without use.
const IDLE: Duration = Duration::from_secs(2);

/// The fixture with sessions that end after [`IDLE`] without use and
/// `lifetime` after they begin.
fn short_sessions(lifetime: Duration) -> Fixture {
    let mut fixture = fixture();
    let auth = Arc::try_unwrap(fixture.app.auth).ok().unwrap();
    fixture.app.auth = Arc::new(auth.with_session_timeouts(IDLE, lifetime));
    fixture
}

/// Request the event stream with one credential header.
async fn request_stream(app: &AppState, credential: (&str, &str)) -> axum::response::Response {
    qrab_redfish::router(app.clone())
        .oneshot(
            Request::builder()
                .uri("/redfish/v1/EventService/SSE")
                .header(credential.0, credential.1)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

/// Open the SSE stream with the session `token`.
async fn stream_with(app: &AppState, token: &str) -> axum::body::BodyDataStream {
    let response = request_stream(app, ("x-auth-token", token)).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().into_data_stream()
}

#[tokio::test]
async fn a_stream_keeps_its_session_from_idling_out_until_the_session_is_deleted() {
    use futures_util::StreamExt;
    let fixture = short_sessions(Duration::from_secs(3600));
    let (token, location) = session(&fixture.app, VIEWER).await;
    let mut body = stream_with(&fixture.app, &token).await;
    // Only the stream uses the session, for longer than it may idle.
    let quiet = tokio::time::timeout(IDLE + Duration::from_secs(1), body.next()).await;
    assert!(
        quiet.is_err(),
        "the stream ended or sent something: {quiet:?}"
    );
    assert_eq!(fixture.app.streams.available(), 1);
    // The session is still valid, and the stream still delivers.
    assert_eq!(
        session_call(&fixture.app, "GET", &location, &token).await.0,
        StatusCode::OK
    );
    record(&fixture, "STOP", json!({}));
    frames_until(&mut body, &sse_id(&fixture, 1)).await;
    // Deleting the session still ends the stream within about a second.
    assert_eq!(
        session_call(&fixture.app, "DELETE", &location, &token)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let ended = tokio::time::timeout(Duration::from_secs(3), async {
        while body.next().await.is_some() {}
    })
    .await;
    assert!(ended.is_ok(), "the stream outlived its deleted session");
    assert_eq!(fixture.app.streams.available(), 2);
}

#[tokio::test]
async fn a_stream_ends_when_its_session_reaches_its_absolute_limit() {
    use futures_util::StreamExt;
    let fixture = short_sessions(Duration::from_secs(4));
    let (token, location) = session(&fixture.app, VIEWER).await;
    let opened = std::time::Instant::now();
    let mut body = stream_with(&fixture.app, &token).await;
    let ended = tokio::time::timeout(Duration::from_secs(8), async {
        while body.next().await.is_some() {}
    })
    .await;
    assert!(ended.is_ok(), "the stream outlived its session");
    // The stream kept its session from idling out until the session's
    // limit, three to four seconds after the session began (the limit
    // counts whole Unix seconds): longer than the session may idle.
    let lasted = opened.elapsed();
    assert!(lasted > IDLE + Duration::from_millis(500), "{lasted:?}");
    assert_eq!(fixture.app.streams.available(), 2);
    assert_eq!(
        session_call(&fixture.app, "GET", &location, &token).await.0,
        StatusCode::UNAUTHORIZED
    );
}

/// Streams opened with a session and with a password count against one
/// account, which may hold only its share; the other accounts keep theirs.
#[tokio::test]
async fn one_account_holds_at_most_its_share_of_event_streams() {
    let mut fixture = fixture();
    fixture.app.streams = Arc::new(qrab_redfish::Streams::new(qrab_redfish::STREAMS));
    let app = &fixture.app;
    let session = login(app, VIEWER).await;
    let password = basic(VIEWER, PASSWORD);
    let credentials = [
        ("x-auth-token", session.as_str()),
        ("authorization", password.as_str()),
    ];
    let mut held = Vec::new();
    for n in 0..qrab_redfish::ACCOUNT_STREAMS {
        let response = request_stream(app, credentials[n % 2]).await;
        assert_eq!(response.status(), StatusCode::OK);
        held.push(response);
    }
    for credential in credentials {
        let response = request_stream(app, credential).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_error(
            &serde_json::from_slice(&body).unwrap(),
            "ServiceTemporarilyUnavailable",
        );
    }
    let admin = login(app, ADMIN).await;
    let response = request_stream(app, ("x-auth-token", &admin)).await;
    assert_eq!(response.status(), StatusCode::OK);
    // A closed stream frees its place.
    held.pop();
    let response = request_stream(app, credentials[1]).await;
    assert_eq!(response.status(), StatusCode::OK);
}
