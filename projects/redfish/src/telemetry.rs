//! The TelemetryService: the live VM metric report, its definitions and
//! this service's resource use.
use crate::{
    AppState, Failure, MANAGER_READ_TIMEOUT, READ_TIMEOUT, Resource, bounded, collection, link,
    principal, rfc3339,
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
};
use manager::pod;
use serde_json::{Value, json};

pub(super) const SERVICE: &str = "/redfish/v1/TelemetryService";
const REPORTS: &str = "/redfish/v1/TelemetryService/MetricReports";
pub(super) const REPORT: &str = "/redfish/v1/TelemetryService/MetricReports/VM";
pub(super) const METRICS: &str = "/redfish/v1/Systems/1/Oem/Qrab/Metrics";

pub(super) async fn service(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let service = json!({
        "@odata.id": SERVICE,
        "@odata.type": "#TelemetryService.v1_4_0.TelemetryService",
        "Id": "TelemetryService",
        "Name": "VM telemetry",
        "ServiceEnabled": true,
        "MetricReports": link(REPORTS),
        "MetricDefinitions": link(DEFINITIONS),
        "MetricReportDefinitions": link(REPORT_DEFINITIONS),
    });
    Ok(Resource(service))
}

pub(super) async fn reports(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let reports = vec![link(REPORT)];
    Ok(Resource(collection(
        REPORTS,
        "MetricReportCollection",
        "VM metric reports",
        reports,
    )))
}

async fn sample(app: &AppState, headers: &HeaderMap) -> Result<pod::VmMetrics, Failure> {
    principal(app, headers).await?;
    let sample = bounded(app, READ_TIMEOUT, app.control.metrics())
        .await
        .ok_or_else(|| Failure::unavailable("Live VM metrics are unavailable."))?;
    Ok(sample)
}

pub(super) async fn metrics(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    let sample = sample(&app, &headers).await?;
    Ok(Resource(json!({
        "@odata.id": METRICS,
        "@odata.type": "#QrabMetrics.v1_0_0.QrabMetrics",
        "Id": "Metrics",
        "Name": "Live QMP VM metrics",
        "Timestamp": rfc3339(sample.observed_unix_ms),
        "LogicalProcessors": sample.logical_processors,
        "MemoryBytes": sample.memory_bytes,
        "BlockReadBytes": sample.block_read_bytes,
        "BlockWriteBytes": sample.block_write_bytes,
        "BlockReadOperations": sample.block_read_operations,
        "BlockWriteOperations": sample.block_write_operations,
        "BlockFlushOperations": sample.block_flush_operations,
        "BlockReadTimeNanoseconds": sample.block_read_time_ns,
        "BlockWriteTimeNanoseconds": sample.block_write_time_ns,
    })))
}

pub(super) fn report(sample: &pod::VmMetrics) -> Value {
    let timestamp = rfc3339(sample.observed_unix_ms);
    let values: Vec<_> = [
        ("LogicalProcessors", sample.logical_processors),
        ("MemoryBytes", sample.memory_bytes),
        ("BlockReadBytes", sample.block_read_bytes),
        ("BlockWriteBytes", sample.block_write_bytes),
        ("BlockReadOperations", sample.block_read_operations),
        ("BlockWriteOperations", sample.block_write_operations),
        ("BlockFlushOperations", sample.block_flush_operations),
        ("BlockReadTimeNanoseconds", sample.block_read_time_ns),
        ("BlockWriteTimeNanoseconds", sample.block_write_time_ns),
    ]
    .into_iter()
    .map(|(name, value)| {
        json!({
            "MetricId": name,
            "MetricProperty": format!("{METRICS}#/{name}"),
            "MetricValue": value.to_string(),
            "Timestamp": timestamp,
        })
    })
    .collect();
    json!({
        "@odata.id": REPORT,
        "@odata.type": "#MetricReport.v1_5_2.MetricReport",
        "Id": "VM",
        "Name": "Live QMP VM report",
        "Timestamp": timestamp,
        "MetricValues": values,
        "MetricReportDefinition": link(&format!("{REPORT_DEFINITIONS}/VM")),
    })
}

pub(super) async fn vm_report(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    Ok(Resource(report(&sample(&app, &headers).await?)))
}

pub(super) const DEFINITIONS: &str = "/redfish/v1/TelemetryService/MetricDefinitions";
pub(super) const REPORT_DEFINITIONS: &str = "/redfish/v1/TelemetryService/MetricReportDefinitions";
fn metric_specs() -> [(&'static str, &'static str, &'static str); 9] {
    [
        ("LogicalProcessors", "{CPU}", "Gauge"),
        ("MemoryBytes", "By", "Gauge"),
        ("BlockReadBytes", "By", "Counter"),
        ("BlockWriteBytes", "By", "Counter"),
        ("BlockReadOperations", "{operation}", "Counter"),
        ("BlockWriteOperations", "{operation}", "Counter"),
        ("BlockFlushOperations", "{operation}", "Counter"),
        ("BlockReadTimeNanoseconds", "ns", "Counter"),
        ("BlockWriteTimeNanoseconds", "ns", "Counter"),
    ]
}

pub(super) async fn definitions(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    Ok(Resource(collection(
        DEFINITIONS,
        "MetricDefinitionCollection",
        "VM metric definitions",
        metric_specs()
            .iter()
            .map(|(name, _, _)| link(&format!("{DEFINITIONS}/{name}")))
            .collect(),
    )))
}

pub(super) async fn definition(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let (_, units, kind) = metric_specs()
        .into_iter()
        .find(|(name, _, _)| *name == id)
        .ok_or_else(Failure::not_found)?;
    Ok(Resource(json!({
        "@odata.id": format!("{DEFINITIONS}/{id}"),
        "@odata.type": "#MetricDefinition.v1_3_5.MetricDefinition",
        "Id": id,
        "Name": id,
        "MetricDataType": "Integer",
        "MetricType": kind,
        "Implementation": "DigitalMeter",
        "Units": units,
        "MetricProperties": [format!("{METRICS}#/{id}")],
    })))
}

pub(super) async fn report_definitions(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    Ok(Resource(collection(
        REPORT_DEFINITIONS,
        "MetricReportDefinitionCollection",
        "VM report definitions",
        vec![link(&format!("{REPORT_DEFINITIONS}/VM"))],
    )))
}

pub(super) async fn report_definition(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let definition = json!({
        "@odata.id": format!("{REPORT_DEFINITIONS}/VM"),
        "@odata.type": "#MetricReportDefinition.v1_4_4.MetricReportDefinition",
        "Id": "VM",
        "Name": "VM metric report",
        "MetricReportDefinitionEnabled": true,
        "MetricReportDefinitionType": "OnRequest",
        "ReportUpdates": "Overwrite",
        "ReportActions": [],
        "MetricReport": link(REPORT),
        "Metrics": metric_specs()
            .iter()
            .map(|(name, _, _)| json!({
                "MetricId": name,
                "MetricProperties": [format!("{METRICS}#/{name}")],
            }))
            .collect::<Vec<_>>(),
    });
    Ok(Resource(definition))
}

pub(super) async fn resources(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Resource<Value>, Failure> {
    principal(&app, &headers).await?;
    let local = pod::ResourceUsage::sample();
    let manager = bounded(&app, MANAGER_READ_TIMEOUT, app.control.resource_usage()).await;
    let resources = json!({
        "@odata.id": "/redfish/v1/Managers/1/Oem/Qrab/Resources",
        "@odata.type": "#QrabServiceResources.v1_0_0.QrabServiceResources",
        "Id": "Resources",
        "Name": "Service resource accounting",
        "Redfish": local,
        "Manager": manager,
    });
    Ok(Resource(resources))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_preserves_integer_counters_and_sample_timestamp() {
        let sample = pod::VmMetrics {
            observed_unix_ms: 1_700_000_000_123,
            memory_bytes: 1_073_741_824,
            block_read_bytes: 9_007_199_254_740_993,
            ..Default::default()
        };
        let report = report(&sample);
        assert_eq!(report["MetricValues"].as_array().unwrap().len(), 9);
        let values = report["MetricValues"].as_array().unwrap();
        let read = values
            .iter()
            .find(|v| v["MetricId"] == "BlockReadBytes")
            .unwrap();
        assert_eq!(read["MetricValue"], "9007199254740993");
        assert_eq!(read["MetricProperty"], format!("{METRICS}#/BlockReadBytes"));
        assert_eq!(read["Timestamp"], report["Timestamp"]);
    }
}
