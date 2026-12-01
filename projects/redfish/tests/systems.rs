//! The service root, the System, its resets and power state, and request admission.
use support::*;

mod support;

#[tokio::test]
async fn resources_have_redfish_shapes_and_links() {
    let fixture = fixture();
    let viewer_session = login(&fixture.app, VIEWER).await;
    let app = &fixture.app;
    write_status(&fixture.config, "running", "running");
    let admin = login(&fixture.app, ADMIN).await;
    let get = |path: &'static str, token: String| async move {
        let (status, _, body) = call(app, "GET", path, Some(&token), "").await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    };
    let versions = get("/redfish", admin.clone()).await;
    assert_eq!(versions, json!({"v1":"/redfish/v1/"}));
    let root = get("/redfish/v1/", admin.clone()).await;
    assert_eq!(root["@odata.id"], "/redfish/v1/");
    assert!(
        root["@odata.type"]
            .as_str()
            .unwrap()
            .starts_with("#ServiceRoot.v1_")
    );
    assert_eq!(root["Systems"]["@odata.id"], "/redfish/v1/Systems");
    assert_eq!(root["Managers"]["@odata.id"], "/redfish/v1/Managers");
    assert_eq!(
        root["EventService"]["@odata.id"],
        "/redfish/v1/EventService"
    );
    assert_eq!(root["UUID"], STATE_ID);
    assert_eq!(get("/redfish/v1", admin.clone()).await, root);

    let systems = get("/redfish/v1/Systems", admin.clone()).await;
    assert_eq!(
        systems["@odata.type"],
        "#ComputerSystemCollection.ComputerSystemCollection"
    );
    assert_eq!(systems["Members@odata.count"], 1);
    assert_eq!(systems["Members"][0]["@odata.id"], SYSTEM_PATH);

    let system = get(SYSTEM_PATH, admin.clone()).await;
    assert!(
        system["@odata.type"]
            .as_str()
            .unwrap()
            .starts_with("#ComputerSystem.v1_")
    );
    assert_eq!(
        (system["Id"].as_str(), system["Name"].as_str()),
        (Some("1"), Some("redfish-vm"))
    );
    assert_eq!(system["SystemType"], "Virtual");
    assert_eq!(system["PowerState"], "On");
    assert_eq!(system["Status"], json!({"State":"Enabled","Health":"OK"}));
    assert_eq!(system["ProcessorSummary"]["LogicalProcessorCount"], 2);
    assert!(system["ProcessorSummary"].get("Count").is_none());
    assert_eq!(system["MemorySummary"]["TotalSystemMemoryGiB"], 1.5);
    let reset = &system["Actions"]["#ComputerSystem.Reset"];
    assert_eq!(reset["target"], RESET);
    assert_eq!(
        reset["ResetType@Redfish.AllowableValues"],
        json!([
            "On",
            "ForceOn",
            "GracefulShutdown",
            "ForceOff",
            "ForceRestart",
            "PowerCycle",
            "Pause",
            "Resume",
            "Nmi",
            "GracefulRestart"
        ])
    );
    assert_eq!(
        system["Links"]["ManagedBy"][0]["@odata.id"],
        "/redfish/v1/Managers/1"
    );
    assert_eq!(system["UUID"], STATE_ID);
    let oem = &system["Actions"]["Oem"];
    assert_eq!(
        oem["#QrabComputerSystem.Freeze"]["target"],
        qrab_redfish::FREEZE_TARGET
    );
    assert_eq!(
        oem["#QrabComputerSystem.Thaw"]["target"],
        qrab_redfish::THAW_TARGET
    );
    assert_eq!(
        oem["#QrabComputerSystem.Update"]["target"],
        qrab_redfish::UPDATE_TARGET
    );
    // Cached guest-agent state, available before QEMU runs.
    assert_eq!(system["Oem"]["Qrab"]["GuestAgent"]["enabled"], true);
    assert_eq!(system["Oem"]["Qrab"]["GuestAgent"]["connected"], false);
    // A disconnected agent reports neither a freeze state nor an update run.
    assert_eq!(
        system["Oem"]["Qrab"]["GuestAgent"]["FreezeState"],
        Value::Null
    );
    assert_eq!(
        system["Oem"]["Qrab"]["GuestAgent"]["LastUpdate"],
        Value::Null
    );
    let admin_config = system["Oem"]["Qrab"]["Configuration"].to_string();
    assert!(admin_config.contains(PORTAL) && admin_config.contains("chap-user"));
    // Viewers get the redacted configuration and no identity.
    let viewer_system = get(SYSTEM_PATH, viewer_session.clone()).await;
    let viewer_config = viewer_system["Oem"]["Qrab"]["Configuration"].to_string();
    for sensitive in [PORTAL, "chap-user", "/run/qrab-auth", STATE_ID] {
        assert!(
            !viewer_system.to_string().contains(sensitive),
            "{sensitive} leaked"
        );
    }
    assert!(viewer_config.contains("\"redacted\":true"));

    let managers = get("/redfish/v1/Managers", admin.clone()).await;
    assert_eq!(
        managers["Members"][0]["@odata.id"],
        "/redfish/v1/Managers/1"
    );
    let manager = get("/redfish/v1/Managers/1", admin.clone()).await;
    assert!(
        manager["@odata.type"]
            .as_str()
            .unwrap()
            .starts_with("#Manager.v1_")
    );
    assert_eq!(manager["ManagerType"], "BMC");
    assert_eq!(
        manager["Links"]["ManagerForServers"][0]["@odata.id"],
        SYSTEM_PATH
    );
    let services = get("/redfish/v1/Managers/1/LogServices", admin.clone()).await;
    assert_eq!(
        services["Members"][0]["@odata.id"],
        "/redfish/v1/Managers/1/LogServices/Events"
    );
    let log = get("/redfish/v1/Managers/1/LogServices/Events", admin.clone()).await;
    assert!(
        log["@odata.type"]
            .as_str()
            .unwrap()
            .starts_with("#LogService.v1_")
    );
    assert_eq!(log["MaxNumberOfRecords"], 256);
    assert_eq!(log["OverWritePolicy"], "WrapsWhenFull");
    assert_eq!(log["Oem"]["Qrab"]["QmpDropped"], 0);
    assert_eq!(log["Status"]["Health"], "OK");

    record(&fixture, "STOP", json!({}));
    record(
        &fixture,
        "BLOCK_IO_ERROR",
        json!({"device":"","node-name":"iscsi-root","operation":"write","action":"report"}),
    );
    let entries = get(
        "/redfish/v1/Managers/1/LogServices/Events/Entries",
        admin.clone(),
    )
    .await;
    assert_eq!(entries["Members@odata.count"], 2);
    let entry = &entries["Members"][1];
    assert_eq!(
        entry["@odata.id"],
        "/redfish/v1/Managers/1/LogServices/Events/Entries/2"
    );
    assert!(
        entry["@odata.type"]
            .as_str()
            .unwrap()
            .starts_with("#LogEntry.v1_")
    );
    assert_eq!(entry["EntryType"], "Oem");
    assert_eq!(entry["Severity"], "Critical");
    assert_eq!(entry["Message"], "BLOCK_IO_ERROR");
    assert_eq!(entry["Created"], "2023-11-14T22:13:20.250Z");
    assert_eq!(entry["Oem"]["Qrab"]["Data"]["node-name"], "iscsi-root");
    assert_eq!(
        get(
            "/redfish/v1/Managers/1/LogServices/Events/Entries/2",
            admin.clone()
        )
        .await,
        *entry
    );
    let (status, _, body) = call(
        app,
        "GET",
        "/redfish/v1/Managers/1/LogServices/Events/Entries/99",
        Some(&admin),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "ResourceNotFound");

    let events = get("/redfish/v1/EventService", admin.clone()).await;
    assert!(
        events["@odata.type"]
            .as_str()
            .unwrap()
            .starts_with("#EventService.v1_")
    );
    assert_eq!(events["ServerSentEventUri"], "/redfish/v1/EventService/SSE");
}

#[tokio::test]
async fn reset_types_map_honestly_and_bad_requests_get_redfish_errors() {
    let mut fixture = fixture();
    write_status(&fixture.config, "running", "paused");
    let admin = login(&fixture.app, ADMIN).await;
    for (body, message_id) in [
        (
            r#"{"ResetType":"PushPowerButton"}"#,
            "ActionParameterNotSupported",
        ),
        (r#"{"ResetType":"Suspend"}"#, "ActionParameterNotSupported"),
        (
            r#"{"ResetType":"Explode"}"#,
            "ActionParameterValueNotInList",
        ),
        (r#"{"Reset":"On"}"#, "ActionParameterMissing"),
        ("not json", "MalformedJSON"),
    ] {
        let (status, _, reply) = call(&fixture.app, "POST", RESET, Some(&admin), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_error(&reply, message_id);
    }
    let paused: manager::pod::Status = serde_json::from_slice(
        &std::fs::read(fixture.config.runtime_dir.join("status.json")).unwrap(),
    )
    .unwrap();
    use manager::pod::Action;
    for (reset_type, action) in [
        ("On", Action::Resume),
        ("ForceOn", Action::Resume),
        ("Resume", Action::Resume),
        ("Pause", Action::Pause),
        ("ForceRestart", Action::Reset),
        ("Nmi", Action::Nmi),
        ("GracefulRestart", Action::Reboot),
        ("GracefulShutdown", Action::Powerdown),
        ("ForceOff", Action::ForceOff),
        ("PowerCycle", Action::ColdRestart),
    ] {
        assert_eq!(
            qrab_redfish::reset_action(reset_type, Some(&paused)).unwrap(),
            Some(action)
        );
    }
    // A powered-off VM's manager starts QEMU again itself.
    let mut off = paused.clone();
    off.phase = manager::pod::Phase::Off;
    off.qemu_pid = None;
    for reset_type in ["On", "ForceOn", "ForceRestart"] {
        assert_eq!(
            qrab_redfish::reset_action(reset_type, Some(&off)).unwrap(),
            Some(Action::On)
        );
    }
    let mut running = paused.clone();
    running.run_state = Some("running".into());
    assert_eq!(
        qrab_redfish::reset_action("On", Some(&running)).unwrap(),
        None
    );
    // An ended instance needs its manager restarted, which Redfish cannot do.
    for (phase, run_state) in [("exited", "shutdown"), ("stopping", "shutdown")] {
        write_status(&fixture.config, phase, run_state);
        let (status, _, reply) = call(
            &fixture.app,
            "POST",
            RESET,
            Some(&admin),
            r#"{"ResetType":"On"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{phase}");
        assert_error(&reply, "OperationNotAllowed");
    }
    // An admin action reaches the manager; with no supervisor it is unavailable.
    fixture.receiver = None;
    let (status, _, reply) = call(
        &fixture.app,
        "POST",
        RESET,
        Some(&admin),
        r#"{"ResetType":"ForceRestart"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error(&reply, "ServiceTemporarilyUnavailable");
    assert_eq!(
        reply["error"]["message"],
        "The VM did not complete the reset."
    );
}

#[tokio::test]
async fn power_state_follows_the_manager_status() {
    let fixture = fixture();
    let viewer = login(&fixture.app, VIEWER).await;
    for (phase, run_state, power, state, health) in [
        (
            "starting",
            "prelaunch",
            json!("PoweringOn"),
            "Starting",
            "OK",
        ),
        ("running", "paused", json!("Paused"), "Quiesced", "OK"),
        (
            "running",
            "guest-panicked",
            json!("On"),
            "Enabled",
            "Critical",
        ),
        (
            "stopping",
            "shutdown",
            json!("PoweringOff"),
            "Disabled",
            "OK",
        ),
        ("failed", "shutdown", json!("Off"), "Disabled", "Critical"),
        ("off", "shutdown", json!("Off"), "StandbyOffline", "OK"),
    ] {
        write_status(&fixture.config, phase, run_state);
        let (_, _, system) = call(&fixture.app, "GET", SYSTEM_PATH, Some(&viewer), "").await;
        assert_eq!(system["PowerState"], power, "{phase} {run_state}");
        assert_eq!(system["Status"], json!({"State":state,"Health":health}));
    }
    std::fs::remove_file(fixture.config.runtime_dir.join("status.json")).unwrap();
    let (_, _, system) = call(&fixture.app, "GET", SYSTEM_PATH, Some(&viewer), "").await;
    assert!(system["PowerState"].is_null());
}

#[tokio::test]
async fn unknown_resources_are_redfish_not_found() {
    let fixture = fixture();
    let admin_session = login(&fixture.app, ADMIN).await;
    let (status, headers, body) = call(
        &fixture.app,
        "GET",
        "/redfish/v1/Chassis/unknown",
        Some(&admin_session),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(headers["odata-version"], "4.0");
    assert_error(&body, "ResourceNotFound");
}

#[test]
fn timestamps_are_rfc3339_utc() {
    assert_eq!(qrab_redfish::rfc3339(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(
        qrab_redfish::rfc3339(951_782_400_123),
        "2000-02-29T00:00:00.123Z"
    );
    assert_eq!(
        qrab_redfish::rfc3339(1_794_441_599_999),
        "2026-11-11T23:59:59.999Z"
    );
}

#[tokio::test]
async fn guest_agent_actions_are_admin_only_and_validated() {
    let fixture = fixture();
    let app = &fixture.app;
    let viewer = login(&fixture.app, VIEWER).await;
    let admin = login(&fixture.app, ADMIN).await;
    for (target, body) in [
        (qrab_redfish::FREEZE_TARGET, ""),
        (qrab_redfish::THAW_TARGET, "{}"),
        (qrab_redfish::UPDATE_TARGET, r#"{"Args":["release=2"]}"#),
    ] {
        let (status, _, reply) = call(app, "POST", target, Some(&viewer), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{target}");
        assert_error(&reply, "InsufficientPrivilege");
        let (status, _, _) = call(app, "POST", target, None, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Admins reach the manager; the agent is not connected yet.
        let (status, _, reply) = call(app, "POST", target, Some(&admin), body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{target}");
        assert_eq!(
            reply["error"]["message"],
            "The guest agent did not complete the request."
        );
    }
    for (body, message_id) in [
        (
            r#"{"Args":["$(reboot)"]}"#,
            "ActionParameterValueFormatError",
        ),
        (r#"{"Args":"release=2"}"#, "ActionParameterValueTypeError"),
        ("[1]", "MalformedJSON"),
    ] {
        let (status, _, reply) =
            call(app, "POST", qrab_redfish::UPDATE_TARGET, Some(&admin), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_error(&reply, message_id);
    }
}

#[tokio::test]
async fn system_answers_in_time_when_the_agent_boot_read_hangs() {
    let mut fixture = fixture();
    let admin_session = login(&fixture.app, ADMIN).await;
    let view = fixture.app.control.config_view().await.unwrap();
    let path = fixture.config.runtime_dir.join("agent.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    fixture.app.control = manager::pod::Backend::Socket(manager::pod::Remote::new(path));
    let replies = [
        ("config", serde_json::to_value(&view).unwrap()),
        (
            "status",
            json!({"phase":"running","ready":true,"manager_pid":1,"manager_start_ticks":1,
            "qemu_pid":2,"qemu_start_ticks":2,"qemu_version":[11,1,3],"run_state":"running",
            "observed_unix_ms":0,"exit_code":null,"detail":null}),
        ),
        (
            "agent_status",
            serde_json::to_value(manager::pod::AgentStatus {
                enabled: true,
                connected: true,
                ..Default::default()
            })
            .unwrap(),
        ),
        ("agent_freeze_status", json!("thawed")),
        (
            "agent_update_status",
            serde_json::to_value(manager::pod::UpdateStatus::default()).unwrap(),
        ),
    ]
    .into_iter()
    .collect();
    let (server, unanswered) = fake_control(listener, replies, &["agent_boot"]);

    let started = std::time::Instant::now();
    let (status, _, system) = tokio::time::timeout(
        Duration::from_secs(5),
        call(&fixture.app, "GET", SYSTEM_PATH, Some(&admin_session), ""),
    )
    .await
    .expect("Systems/1 waited on the unanswered agent_boot");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "Systems/1 took {elapsed:?}"
    );
    assert_eq!(status, StatusCode::OK, "{system}");
    assert_eq!(
        unanswered.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "agent_boot was not requested"
    );
    // Boot data is unknown: only the BootOptions link remains.
    assert_eq!(
        system["Boot"],
        json!({"BootOptions":{"@odata.id":"/redfish/v1/Systems/1/BootOptions"}})
    );
    // Everything else is intact.
    assert_eq!(system["PowerState"], "On", "{system}");
    assert_eq!(system["Status"]["State"], "Enabled", "{system}");
    assert_eq!(system["UUID"], STATE_ID, "{system}");
    assert_eq!(system["Name"], "redfish-vm", "{system}");
    let agent = &system["Oem"]["Qrab"]["GuestAgent"];
    assert_eq!(agent["connected"], true, "{agent}");
    assert_eq!(agent["FreezeState"], "Thawed", "{agent}");
    assert_eq!(agent["LastUpdate"]["State"], "Idle", "{agent}");
    assert!(
        system["Oem"]["Qrab"]["Configuration"].is_object(),
        "{system}"
    );
    server.abort();
}

#[tokio::test]
async fn system_reports_freeze_state_and_last_update_with_viewer_redaction() {
    let mut fixture = fixture();
    let admin_session = login(&fixture.app, ADMIN).await;
    let viewer_session = login(&fixture.app, VIEWER).await;
    let view = fixture.app.control.config_view().await.unwrap();
    let path = fixture.config.runtime_dir.join("agent.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    fixture.app.control = manager::pod::Backend::Socket(manager::pod::Remote::new(path));
    let update = manager::pod::UpdateStatus {
        state: manager::pod::UpdateState::Failed,
        run_id: 3,
        args: vec!["release=secret".into()],
        started_unix_ms: Some(1_700_000_000_000),
        finished_unix_ms: Some(1_700_000_001_500),
        exit_code: Some(2),
        error: Some("hook failed at /srv/private".into()),
        output: "token=abc".into(),
        output_truncated: true,
        hook_installed: true,
        ..Default::default()
    };
    let replies: std::collections::BTreeMap<&str, Value> = [
        ("config", serde_json::to_value(&view).unwrap()),
        (
            "status",
            json!({"phase":"running","ready":true,"manager_pid":1,"manager_start_ticks":1,
            "qemu_pid":2,"qemu_start_ticks":2,"qemu_version":[11,1,3],"run_state":"running",
            "observed_unix_ms":0,"exit_code":null,"detail":null}),
        ),
        (
            "agent_status",
            serde_json::to_value(manager::pod::AgentStatus {
                enabled: true,
                connected: true,
                version: Some("1.0".into()),
                ..Default::default()
            })
            .unwrap(),
        ),
        ("agent_freeze_status", json!("frozen")),
        (
            "agent_update_status",
            serde_json::to_value(&update).unwrap(),
        ),
    ]
    .into_iter()
    .collect();
    let (server, _) = fake_control(listener, replies, &[]);

    let (status, _, admin) = call(&fixture.app, "GET", SYSTEM_PATH, Some(&admin_session), "").await;
    assert_eq!(status, StatusCode::OK, "{admin}");
    let agent = &admin["Oem"]["Qrab"]["GuestAgent"];
    assert_eq!(agent["connected"], true, "{agent}");
    assert_eq!(agent["FreezeState"], "Frozen", "{agent}");
    assert_eq!(
        agent["LastUpdate"],
        json!({"State":"Failed","RunId":3,"HookInstalled":true,"ExitCode":2,"Signal":null,
            "StartTime":"2023-11-14T22:13:20.000Z","EndTime":"2023-11-14T22:13:21.500Z",
            "Args":["release=secret"],"Output":"token=abc","OutputTruncated":true,
            "Error":"hook failed at /srv/private"})
    );

    let (status, _, viewer) =
        call(&fixture.app, "GET", SYSTEM_PATH, Some(&viewer_session), "").await;
    assert_eq!(status, StatusCode::OK, "{viewer}");
    let agent = &viewer["Oem"]["Qrab"]["GuestAgent"];
    assert_eq!(agent["FreezeState"], "Frozen", "{agent}");
    let last = &agent["LastUpdate"];
    assert_eq!(
        (
            &last["State"],
            &last["RunId"],
            &last["ExitCode"],
            &last["HookInstalled"]
        ),
        (&json!("Failed"), &json!(3), &json!(2), &json!(true)),
        "{last}"
    );
    for hidden in ["Args", "Output", "OutputTruncated", "Error"] {
        assert!(last.get(hidden).is_none(), "{hidden} in {last}");
    }
    let text = viewer.to_string();
    for hidden in ["release=secret", "token=abc", "/srv/private"] {
        assert!(!text.contains(hidden), "{hidden} in {text}");
    }
    server.abort();
}

#[tokio::test]
async fn admission_is_shared_and_held_through_slow_response_bodies() {
    let mut fixture = fixture();
    fixture.app.requests = Arc::new(Semaphore::new(1));
    let token = login(&fixture.app, VIEWER).await;
    let first = qrab_redfish::router(fixture.app.clone())
        .oneshot(
            Request::builder()
                .uri("/redfish/v1/")
                .header("x-auth-token", &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(fixture.app.requests.available_permits(), 0);
    let (status, _, body) =
        call(&fixture.app, "GET", "/redfish/v1/Systems", Some(&token), "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error(&body, "ServiceTemporarilyUnavailable");
    let health = qrab_redfish::router(fixture.app.clone())
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    drop(first);
    assert_eq!(fixture.app.requests.available_permits(), 1);
    assert_eq!(
        call(&fixture.app, "GET", "/redfish/v1/Systems", Some(&token), "")
            .await
            .0,
        StatusCode::OK
    );
}

/// The manager's status record of a running VM.
fn running_status() -> Value {
    json!({"phase":"running","ready":true,"manager_pid":1,"manager_start_ticks":1,
        "qemu_pid":2,"qemu_start_ticks":2,"qemu_version":[11,1,3],"run_state":"running",
        "observed_unix_ms":0,"exit_code":null,"detail":null})
}

/// Parallel reads share Redfish's few manager calls instead of opening a
/// control connection for each, which would run into the manager's limit.
#[tokio::test]
async fn parallel_system_reads_hold_at_most_the_manager_call_slots() {
    let mut fixture = fixture();
    let token = login(&fixture.app, VIEWER).await;
    let view = fixture.app.control.config_view().await.unwrap();
    let path = fixture.config.runtime_dir.join("control.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    fixture.app.control = manager::pod::Backend::Socket(manager::pod::Remote::new(path));
    let replies = [
        ("config", serde_json::to_value(&view).unwrap()),
        ("status", running_status()),
        (
            "inventory",
            serde_json::to_value(manager::pod::HardwareInventory::default()).unwrap(),
        ),
        (
            "agent_status",
            serde_json::to_value(manager::pod::AgentStatus::default()).unwrap(),
        ),
    ]
    .into_iter()
    .collect();
    // Each reply takes a moment, so that the reads overlap, but no read may
    // outlast its bound: a call cut short closes its connection, and the next
    // call's new one could be counted here before that close.
    let (server, peak) = counting_control(listener, replies, Duration::from_millis(2));
    let reads = (0..8).map(|_| call(&fixture.app, "GET", SYSTEM_PATH, Some(&token), ""));
    for (status, _, system) in futures_util::future::join_all(reads).await {
        assert_eq!(status, StatusCode::OK, "{system}");
        assert_eq!(system["PowerState"], "On", "{system}");
    }
    let peak = peak.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        peak <= qrab_redfish::MANAGER_CALLS,
        "{peak} control connections at once"
    );
    server.abort();
}

/// A manager that does not answer costs each request one bound: a read that
/// needs the VM's status answers 503 rather than a null power state, and On
/// is refused rather than guessed.
#[tokio::test]
async fn reads_fail_in_bounded_time_when_the_manager_does_not_answer() {
    let mut fixture = fixture();
    let token = login(&fixture.app, ADMIN).await;
    let view = fixture.app.control.config_view().await.unwrap();
    let path = fixture.config.runtime_dir.join("control.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    fixture.app.control = manager::pod::Backend::Socket(manager::pod::Remote::new(path));
    let replies = [("config", serde_json::to_value(&view).unwrap())]
        .into_iter()
        .collect();
    let (server, _) = fake_control(listener, replies, &["status", "probe"]);
    let app = &fixture.app;
    let on = json!({"ResetType": "On"}).to_string();
    let readyz = Request::builder()
        .uri("/readyz")
        .body(Body::empty())
        .unwrap();
    let started = std::time::Instant::now();
    let (system, chassis, reset, manager, ready) =
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                call(app, "GET", SYSTEM_PATH, Some(&token), ""),
                call(app, "GET", "/redfish/v1/Chassis/1", Some(&token), ""),
                call(app, "POST", RESET, Some(&token), &on),
                call(app, "GET", "/redfish/v1/Managers/1", Some(&token), ""),
                qrab_redfish::router(app.clone()).oneshot(readyz),
            )
        })
        .await
        .expect("a request waited on the silent manager");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "the requests took {elapsed:?}"
    );
    for (status, _, body) in [&system, &chassis, &reset] {
        assert_eq!(*status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_error(body, "ServiceTemporarilyUnavailable");
    }
    assert_eq!(manager.0, StatusCode::OK, "{}", manager.2);
    assert_eq!(manager.2["Status"]["Health"], "Warning");
    assert_eq!(ready.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    server.abort();
}

/// Manual independent-client target. It is the real router/auth implementation
/// with a deterministic manager fixture, not a booted VM or conformance claim.
/// Bind only loopback, use ephemeral test credentials, and keep it time bounded.
#[tokio::test]
#[ignore = "explicit loopback target for independent Redfish clients"]
async fn independent_client_fixture_server() {
    let mut fixture = fixture();
    write_status(&fixture.config, "running", "running");
    drop(fixture.receiver.take());
    let accounts =
        std::env::var("REDFISH_LOCAL_ACCOUNTS_FILE").expect("ephemeral test account file required");
    let auth = Arc::try_unwrap(fixture.app.auth)
        .ok()
        .unwrap()
        .with_local_accounts(std::path::Path::new(&accounts))
        .unwrap()
        .with_public_discovery(true);
    fixture.app.auth = Arc::new(auth);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:18881")
        .await
        .unwrap();
    println!("Independent Redfish fixture listening on http://127.0.0.1:18881 (600 seconds)");
    axum::serve(listener, qrab_redfish::router(fixture.app.clone()))
        .with_graceful_shutdown(async { tokio::time::sleep(Duration::from_secs(600)).await })
        .await
        .unwrap();
}
