//! Native inventory, hardware and boot routes over the control socket.
use support::*;

mod support;

#[tokio::test]
async fn native_inventory_is_discoverable_authenticated_and_redacted() {
    let mut fixture = fixture();
    fixture.receiver = None;
    write_status(&fixture.config, "running", "running");
    let token = login(&fixture.app, VIEWER).await;
    for path in [
        "/redfish/v1/Chassis",
        "/redfish/v1/Chassis/1",
        "/redfish/v1/Systems/1/ResetActionInfo",
        "/redfish/v1/Systems/1/Memory",
        "/redfish/v1/Systems/1/Memory/1",
        "/redfish/v1/Systems/1/EthernetInterfaces",
        "/redfish/v1/Systems/1/SimpleStorage",
        "/redfish/v1/Systems/1/SimpleStorage/1",
    ] {
        assert_eq!(
            call(&fixture.app, "GET", path, None, "").await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, _, body) = call(&fixture.app, "GET", path, Some(&token), "").await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["@odata.id"], path);
        for secret in [PORTAL, "chap-user", "/run/qrab-auth", STATE_ID] {
            assert!(
                !body.to_string().contains(secret),
                "{path}: leaked {secret}"
            );
        }
        if let Some(members) = body["Members"].as_array() {
            for member in members {
                assert_eq!(
                    call(
                        &fixture.app,
                        "GET",
                        member["@odata.id"].as_str().unwrap(),
                        Some(&token),
                        ""
                    )
                    .await
                    .0,
                    StatusCode::OK
                );
            }
        }
    }
    for path in [
        "/redfish/v1/Systems/1/Processors",
        "/redfish/v1/Systems/1/Processors/1",
    ] {
        let (status, _, body) = call(&fixture.app, "GET", path, Some(&token), "").await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    // The live hardware inventory reads processors from QMP, which this
    // fixture does not run.
    let (_, _, memory) = call(
        &fixture.app,
        "GET",
        "/redfish/v1/Systems/1/Memory/1",
        Some(&token),
        "",
    )
    .await;
    assert_eq!(memory["CapacityMiB"], 1536);
    let (_, _, nics) = call(
        &fixture.app,
        "GET",
        "/redfish/v1/Systems/1/EthernetInterfaces",
        Some(&token),
        "",
    )
    .await;
    assert_eq!(nics["Members@odata.count"], 0);
    for path in [
        "/redfish/v1/Systems/1/Memory/2",
        "/redfish/v1/Systems/1/Unknown",
        "/redfish/v1/Systems/1/Memory/01",
    ] {
        let (status, _, body) = call(&fixture.app, "GET", path, Some(&token), "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_error(&body, "ResourceNotFound");
    }
}

#[tokio::test]
async fn native_hardware_and_boot_routes_round_trip_over_the_control_socket() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut fixture = fixture();
    let path = fixture.config.runtime_dir.join("hardware.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    fixture.app.control = manager::pod::Backend::Socket(manager::pod::Remote::new(path));
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        stream.get_mut().write_all(b"{\"protocol\":\"qrab-control\",\"version\":1,\"vm\":\"test\",\"operations\":[\"inventory\",\"agent_boot\",\"agent_boot_next\"]}\n").await.unwrap();
        let hardware = manager::pod::HardwareInventory {
            observed_unix_ms: 1_700_000_000_123,
            processors: vec![manager::pod::ProcessorInventory {
                id: "socket-0".into(),
                socket: Some(0),
                total_threads: 4,
                total_cores: Some(2),
                model: Some("test-x86-cpu".into()),
            }],
            drives: vec![manager::pod::DriveInventory {
                id: "disk-root".into(),
                capacity_bytes: Some(1048576),
                read_only: false,
                removable: false,
                media_present: true,
                encrypted: false,
                format: Some("raw".into()),
                io_failed: false,
                counters: Some(manager::pod::DriveCounters {
                    read_bytes: 4096,
                    write_bytes: 8192,
                    ..Default::default()
                }),
            }],
        };
        let mut boot = manager::pod::BootSnapshot {
            observed_unix_ms: 1_700_000_000_123,
            state: manager::pod::BootState {
                efi_runtime_available: true,
                boot_order: vec!["Boot0001".into()],
                boot_next: None,
                options: vec![manager::pod::BootOption {
                    reference: "Boot0001".into(),
                    description: "Linux".into(),
                    active: true,
                }],
            },
        };
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).await.unwrap() == 0 {
                break;
            }
            let request: Value = serde_json::from_str(&line).unwrap();
            let result = match request["op"].as_str().unwrap() {
                "inventory" => serde_json::to_value(&hardware).unwrap(),
                "agent_boot" => serde_json::to_value(&boot).unwrap(),
                "agent_boot_next" => {
                    boot.state.boot_next = request["reference"].as_str().map(str::to_owned);
                    serde_json::to_value(&boot).unwrap()
                }
                other => panic!("unexpected control operation {other}"),
            };
            let reply = json!({"v":1,"id":request["id"],"result":result}).to_string() + "\n";
            stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let viewer = login(&fixture.app, VIEWER).await;
    let admin = login(&fixture.app, ADMIN).await;
    let paths = [
        "/redfish/v1/Systems/1/BootOptions",
        "/redfish/v1/Systems/1/BootOptions/Boot0001",
    ];
    for path in paths {
        let (status, _, body) = call(&fixture.app, "GET", path, Some(&viewer), "").await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["@odata.id"], path);
    }
    let body = r#"{"Boot":{"BootSourceOverrideEnabled":"Once","BootSourceOverrideTarget":"UefiBootNext","BootNext":"Boot0001"}}"#;
    assert_eq!(
        call(&fixture.app, "PATCH", SYSTEM_PATH, Some(&viewer), body)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&fixture.app, "PATCH", SYSTEM_PATH, Some(&admin), body)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &fixture.app,
            "PATCH",
            SYSTEM_PATH,
            Some(&admin),
            r#"{"Boot":{"BootSourceOverrideEnabled":"Disabled"}}"#
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    server.abort();
}
