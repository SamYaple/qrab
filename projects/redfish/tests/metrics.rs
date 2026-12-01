//! The Prometheus exporter.
use support::*;

mod support;

#[tokio::test]
async fn prometheus_scrape_is_valid_sanitized_viewer_data_and_coalesced() {
    use std::collections::{BTreeMap, BTreeSet};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut fixture = fixture();
    // The full admin view still carries the iSCSI portal/IQN and NIC MACs.
    let mut view = fixture.app.control.config_view().await.unwrap();
    view.nics
        .push(serde_json::from_value(json!({"id":"lan","mac":GUEST_MAC})).unwrap());
    view.nics.push(
        serde_json::from_value(json!({"id":"02-00-00-00-00-09","mac":"02:00:00:00:00:09"}))
            .unwrap(),
    );
    assert!(serde_json::to_string(&view).unwrap().contains(PORTAL));
    let path = fixture.config.runtime_dir.join("prometheus.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    fixture.app.control = manager::pod::Backend::Socket(manager::pod::Remote::new(path));
    let drive = |id: &str, read_bytes| manager::pod::DriveInventory {
        id: id.into(),
        capacity_bytes: Some(1 << 30),
        read_only: false,
        removable: false,
        media_present: true,
        encrypted: false,
        format: Some("raw".into()),
        io_failed: false,
        counters: Some(manager::pod::DriveCounters {
            read_bytes,
            write_bytes: 8192,
            read_operations: 3,
            write_operations: 4,
            flush_operations: 1,
        }),
    };
    let interface = |name: &str, mac: Option<&str>| manager::pod::NetworkInterface {
        name: name.into(),
        hardware_address: mac.map(str::to_owned),
        ip_addresses: vec![manager::pod::NetworkAddress {
            address: GUEST_IP.into(),
            prefix: 24,
        }],
        statistics: Some(manager::pod::NetworkStatistics {
            rx_bytes: 1000,
            rx_packets: 10,
            tx_bytes: 2000,
            tx_packets: 20,
            ..Default::default()
        }),
        interface_enabled: Some(true),
        link_up: Some(true),
    };
    let replies: BTreeMap<&str, Value> = [
        (
            "status",
            json!({"phase":"running","ready":true,"manager_pid":1,"manager_start_ticks":1,
            "qemu_pid":2,"qemu_start_ticks":2,"qemu_version":[11,1,3],"run_state":"running",
            "observed_unix_ms":0,"exit_code":null,"detail":"/run/qrab/private"}),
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
        (
            "metrics",
            serde_json::to_value(manager::pod::VmMetrics {
                observed_unix_ms: 1_700_000_000_123,
                logical_processors: 4,
                memory_bytes: 3_221_225_472,
                ..Default::default()
            })
            .unwrap(),
        ),
        (
            "inventory",
            serde_json::to_value(manager::pod::HardwareInventory {
                observed_unix_ms: 1_700_000_000_123,
                processors: vec![],
                drives: vec![
                    drive("disk-root", 4096),
                    drive("iqn.2026-11.com.example:leak", 1),
                ],
            })
            .unwrap(),
        ),
        ("config", serde_json::to_value(&view).unwrap()),
        (
            "agent_network",
            serde_json::to_value(manager::pod::GuestNetworkSnapshot {
                observed_unix_ms: 1_700_000_000_123,
                interfaces: vec![
                    interface("enp1s0", Some(&GUEST_MAC.to_ascii_uppercase())),
                    interface("lo", None),
                ],
            })
            .unwrap(),
        ),
    ]
    .into_iter()
    .collect();
    let replies = Arc::new(replies);
    let counts = Arc::new(std::sync::Mutex::new(BTreeMap::<String, u64>::new()));
    let server = {
        let counts = counts.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (counts, replies) = (counts.clone(), replies.clone());
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let hello = json!({"protocol":"qrab-control","version":1,"vm":"test",
                        "operations":replies.keys().collect::<Vec<_>>()})
                    .to_string()
                        + "\n";
                    stream.get_mut().write_all(hello.as_bytes()).await.unwrap();
                    loop {
                        let mut line = String::new();
                        if stream.read_line(&mut line).await.unwrap() == 0 {
                            return;
                        }
                        let request: Value = serde_json::from_str(&line).unwrap();
                        let op = request["op"].as_str().unwrap().to_owned();
                        let result = replies
                            .get(op.as_str())
                            .unwrap_or_else(|| panic!("unexpected {op}"))
                            .clone();
                        *counts.lock().unwrap().entry(op).or_default() += 1;
                        let reply =
                            json!({"v":1,"id":request["id"],"result":result}).to_string() + "\n";
                        stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
                    }
                });
            }
        })
    };

    let (status, headers, text) = scrape(&fixture.app, "GET", "/metrics").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        headers["content-type"],
        qrab_redfish::prometheus::CONTENT_TYPE
    );
    let (_, _, again) = scrape(&fixture.app, "GET", "/metrics").await;
    assert_eq!(
        again, text,
        "a scrape inside the window reuses the collection"
    );
    {
        let counts = counts.lock().unwrap();
        assert_eq!(counts.get("metrics"), Some(&1), "{counts:?}");
        assert_eq!(counts.len(), 6, "{counts:?}");
        assert!(counts.values().all(|n| *n == 1), "{counts:?}");
    }

    let samples = parse_exposition(&text);
    let value = |name: &str, label: Option<(&str, &str)>| {
        samples
            .iter()
            .find(|(n, labels, _)| {
                n == name
                    && label.is_none_or(|(k, v)| labels.iter().any(|(lk, lv)| lk == k && lv == v))
            })
            .map(|(_, _, v)| *v)
    };
    let families: BTreeSet<_> = samples.iter().map(|(n, _, _)| n.as_str()).collect();
    for family in [
        "qrab_redfish_build_info",
        "qrab_vm_power_state",
        "qrab_vm_health",
        "qrab_vm_vcpus",
        "qrab_vm_memory_configured_bytes",
        "qrab_vm_block_read_bytes_total",
        "qrab_vm_block_write_bytes_total",
        "qrab_vm_block_read_ops_total",
        "qrab_vm_block_write_ops_total",
        "qrab_vm_nic_rx_bytes_total",
        "qrab_vm_nic_tx_bytes_total",
        "qrab_vm_nic_rx_packets_total",
        "qrab_vm_nic_tx_packets_total",
        "qrab_vm_guest_agent_connected",
        "qrab_vm_qmp_events_dropped_total",
    ] {
        assert!(families.contains(family), "missing {family}:\n{text}");
    }
    assert_eq!(
        value("qrab_vm_power_state", Some(("state", "On"))),
        Some(1.0)
    );
    assert_eq!(
        value("qrab_vm_power_state", Some(("state", "Off"))),
        Some(0.0)
    );
    assert_eq!(value("qrab_vm_health", None), Some(0.0));
    assert_eq!(value("qrab_vm_vcpus", None), Some(4.0));
    assert_eq!(
        value("qrab_vm_memory_configured_bytes", None),
        Some(3_221_225_472.0)
    );
    assert_eq!(
        value(
            "qrab_vm_block_read_bytes_total",
            Some(("drive", "disk-root"))
        ),
        Some(4096.0)
    );
    assert_eq!(
        value("qrab_vm_nic_tx_bytes_total", Some(("nic", "lan"))),
        Some(2000.0)
    );
    assert_eq!(value("qrab_vm_guest_agent_connected", None), Some(1.0));
    // Only configured, safe drive and NIC ids become label values; the
    // scraper attaches the vm/pod/instance target labels.
    for (name, labels, _) in &samples {
        for (key, value) in labels {
            assert!(
                !matches!(key.as_str(), "vm" | "pod" | "instance" | "namespace"),
                "{name}"
            );
            assert!(!sensitive(value), "{name}{{{key}={value:?}}}");
        }
    }
    assert_eq!(label_set(&samples, "drive"), BTreeSet::from(["disk-root"]));
    assert_eq!(label_set(&samples, "nic"), BTreeSet::from(["lan"]));
    let lower = text.to_ascii_lowercase();
    for secret in [
        PORTAL,
        "iqn.",
        GUEST_MAC,
        "02:00:00:00:00:09",
        GUEST_IP,
        "enp1s0",
        "/run/",
    ] {
        assert!(
            !lower.contains(&secret.to_ascii_lowercase()),
            "{secret} leaked:\n{text}"
        );
    }

    server.abort();
}

#[tokio::test]
async fn metrics_listener_serves_only_metrics_and_the_api_never_does() {
    let mut fixture = fixture();
    let admin_session = login(&fixture.app, ADMIN).await;
    fixture.receiver = None; // A down manager still yields a valid, partial exposition.
    let (status, _, text) = scrape(&fixture.app, "GET", "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    let samples = parse_exposition(&text);
    assert!(samples.iter().any(|(n, _, _)| n == "qrab_vm_power_state"));
    assert!(
        !samples.iter().any(|(n, _, _)| n == "qrab_vm_vcpus"),
        "no invented zeroes"
    );
    for path in [
        "/",
        "/redfish",
        "/redfish/v1/",
        "/healthz",
        "/readyz",
        "/metrics/",
        "/redfish/v1/Systems/1/Oem/Qrab/Metrics",
    ] {
        assert_eq!(
            scrape(&fixture.app, "GET", path).await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        assert_eq!(
            scrape(&fixture.app, method, "/metrics").await.0,
            StatusCode::METHOD_NOT_ALLOWED,
            "{method}"
        );
    }
    for token in [None, Some(admin_session.clone())] {
        let (status, _, body) = call(&fixture.app, "GET", "/metrics", token.as_deref(), "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_error(&body, "ResourceNotFound");
    }
}
