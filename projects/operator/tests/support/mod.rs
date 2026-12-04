//! Fixtures shared by the operator's integration tests.
#![allow(dead_code)]
use qrab_operator::{api::VirtualMachine, settings::Settings};
use serde_json::{Value, json};

pub fn settings() -> Settings {
    Settings {
        namespace: "qrab".into(),
        vm_image: format!(
            "registry.example.org/qrab/manager@sha256:{}",
            "a".repeat(64)
        ),
        #[cfg(feature = "node-agent")]
        nic_addresses: None,
    }
}

pub fn vm() -> VirtualMachine {
    serde_json::from_value(json!({"apiVersion":"qrab.dev/v1alpha1","kind":"VirtualMachine","metadata":{"name":"test-vm","namespace":"qrab","uid":"owner-one","generation":1},"spec":{"stateVolumeClaim":"test-state"}})).unwrap()
}

pub fn with_iscsi() -> VirtualMachine {
    let mut machine = vm();
    machine.spec.storage_node = Some("node-c".into());
    machine.spec.iscsi_disks=serde_json::from_value(json!([{"id":"qrab-probe","portal":"192.0.2.1:3260","target":"iqn.2026-11.dev.qrab:qrab.disk.demo","lun":0,"username":"qrab-demo","passwordSecret":{"name":"qrab-demo-iscsi"}}])).unwrap();
    machine
}

pub fn env(container: &Value) -> std::collections::BTreeMap<String, Value> {
    container["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let value = e
                .get("value")
                .cloned()
                .unwrap_or_else(|| e["valueFrom"].clone());
            (e["name"].as_str().unwrap().to_owned(), value)
        })
        .collect()
}
