//! The TelemetryService's live report.
use support::*;

mod support;

#[tokio::test]
async fn telemetry_discovery_and_live_failure_are_authenticated() {
    let mut fixture = fixture();
    fixture.receiver = None; // No VM supervisor: live queries must fail, never invent zeroes.
    let viewer = login(&fixture.app, VIEWER).await;
    for (path, expected) in [
        ("/redfish/v1/TelemetryService", StatusCode::OK),
        ("/redfish/v1/TelemetryService/MetricReports", StatusCode::OK),
        (
            "/redfish/v1/TelemetryService/MetricReports/VM",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "/redfish/v1/Systems/1/Oem/Qrab/Metrics",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        assert_eq!(
            call(&fixture.app, "GET", path, None, "").await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, _, body) = call(&fixture.app, "GET", path, Some(&viewer), "").await;
        assert_eq!(status, expected, "{path}: {body}");
        if expected == StatusCode::SERVICE_UNAVAILABLE {
            assert_error(&body, "ServiceTemporarilyUnavailable");
        }
    }
}

#[tokio::test]
async fn live_report_round_trips_through_the_manager_control_socket() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut fixture = fixture();
    let path = fixture.config.runtime_dir.join("metrics.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    fixture.app.control = manager::pod::Backend::Socket(manager::pod::Remote::new(path));
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        stream.get_mut().write_all(b"{\"protocol\":\"qrab-control\",\"version\":1,\"vm\":\"test\",\"operations\":[\"metrics\"]}\n").await.unwrap();
        // Reuse one connection for both report and MetricProperty resource.
        for _ in 0..2 {
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["op"], "metrics");
            let sample = manager::pod::VmMetrics {
                observed_unix_ms: 1_700_000_000_123,
                logical_processors: 4,
                memory_bytes: 3_221_225_472,
                block_read_bytes: 4096,
                ..Default::default()
            };
            let reply = json!({"v":1,"id":request["id"],"result":sample}).to_string() + "\n";
            stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let viewer = login(&fixture.app, VIEWER).await;
    let (status, _, report) = call(
        &fixture.app,
        "GET",
        "/redfish/v1/TelemetryService/MetricReports/VM",
        Some(&viewer),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let value = report["MetricValues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["MetricId"] == "BlockReadBytes")
        .unwrap();
    assert_eq!(value["MetricValue"], "4096");
    let property = value["MetricProperty"].as_str().unwrap();
    let (path, pointer) = property.split_once('#').unwrap();
    let (status, _, metrics) = call(&fixture.app, "GET", path, Some(&viewer), "").await;
    assert_eq!(status, StatusCode::OK, "{metrics}");
    assert_eq!(metrics.pointer(pointer).unwrap(), 4096);
    assert_eq!(metrics["Timestamp"], report["Timestamp"]);
    server.await.unwrap();
}
