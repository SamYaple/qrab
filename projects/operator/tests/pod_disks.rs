//! VM Pod disks: hand-declared iSCSI disks and CSI block claims.
use kube::ResourceExt;
use qrab_operator::{
    api::{self, VirtualMachine},
    resources,
};
use serde_json::{Value, json};
use support::{settings, vm, with_iscsi};

mod support;

#[test]
fn native_iscsi_uses_secret_files_and_derived_initiator_without_block_devices() {
    let machine = with_iscsi();
    let desired = resources::render(&machine, &settings()).unwrap();
    let config: Value =
        serde_json::from_str(&desired.config.data.as_ref().unwrap()["vm.json"]).unwrap();
    let disk = &config["iscsi_disks"][0];
    assert_eq!(
        disk["initiator_name"],
        "iqn.2026-11.dev.qrab:qrab.vm.owner-one"
    );
    assert_eq!(disk["password_file"], "/run/qrab-auth/qrab-probe/password");
    assert!(disk.get("password").is_none());
    let pod = serde_json::to_value(&desired.pod).unwrap();
    assert_eq!(
        pod["spec"]["nodeSelector"]["kubernetes.io/hostname"],
        "node-c"
    );
    let auth = pod["spec"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "iscsi-auth-qrab-probe")
        .unwrap();
    assert_eq!(auth["secret"]["defaultMode"], 288);
    assert!(pod["spec"]["containers"][0].get("volumeDevices").is_none());
    assert!(resources::pod_matches(&desired.pod, &desired));
    let mut scheduled = desired.pod.clone();
    scheduled.spec.as_mut().unwrap().scheduling_gates = None;
    assert!(
        resources::pod_matches(&scheduled, &desired),
        "removing the ownership gate must not restart a VM"
    );
    let mut stored = desired.pod.clone();
    stored.spec.as_mut().unwrap().containers[0]
        .volume_mounts
        .as_mut()
        .unwrap()
        .iter_mut()
        .find(|m| m.name == "iscsi-auth-qrab-probe")
        .unwrap()
        .read_only = Some(false);
    assert!(!resources::pod_matches(&stored, &desired));
}

#[test]
fn native_disk_configuration_requires_pinning_and_valid_unique_endpoints() {
    let mut machine = with_iscsi();
    machine.spec.storage_node = None;
    assert!(resources::render(&machine, &settings()).is_err());
    machine = with_iscsi();
    machine.spec.iscsi_disks[0].portal = "iscsi://user:password@host".into();
    assert!(resources::render(&machine, &settings()).is_err());
    machine = with_iscsi();
    machine.spec.iscsi_disks[0].boot_index = Some(1);
    assert!(resources::render(&machine, &settings()).is_err());
    machine = with_iscsi();
    machine
        .spec
        .iscsi_disks
        .push(machine.spec.iscsi_disks[0].clone());
    assert!(resources::render(&machine, &settings()).is_err());
}

#[test]
fn disk_specs_are_keyed_by_id_and_never_shrink() {
    let crd = api::crd();
    let disks = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]
        ["disks"];
    assert_eq!(disks["x-kubernetes-list-map-keys"], json!(["id"]));
    assert!(
        disks["items"]["x-kubernetes-validations"]
            .to_string()
            .contains("self.sizeBytes >= oldSelf.sizeBytes")
    );
}

fn with_csi() -> (VirtualMachine, qrab_operator::provision::Provisioned) {
    let mut machine = vm();
    machine.spec.disks = serde_json::from_value(json!([
        {"id":"root","sizeBytes":67108864,"bootIndex":0},
        {"id":"scratch","sizeBytes":16777216,"readOnly":true}
    ]))
    .unwrap();
    let block = |id: &str, capacity, read_only, boot_index| qrab_operator::csi::BlockAttached {
        id: id.into(),
        claim: format!("test-vm-disk-{id}"),
        capacity_bytes: capacity,
        read_only,
        boot_index,
    };
    let provisioned = qrab_operator::provision::Provisioned::block(vec![
        block("root", 67108864, false, Some(0)),
        block("scratch", 0, true, None),
    ]);
    (machine, provisioned)
}

fn render_csi(
    machine: &VirtualMachine,
    provisioned: &qrab_operator::provision::Provisioned,
) -> qrab_operator::Result<resources::Desired> {
    resources::render_disks(
        machine,
        &settings(),
        &resources::Inputs {
            provisioned,
            boot: resources::GuestSize::of(machine),
            #[cfg(feature = "node-agent")]
            nics: &[],
        },
        &resources::Incarnation::of(machine),
    )
}

#[test]
fn csi_disks_map_their_claims_as_raw_block_devices_for_host_device_blockdevs() {
    let (machine, provisioned) = with_csi();
    // Unpinned: a CSI volume carries its own topology.
    assert!(machine.spec.storage_node.is_none());
    let desired = render_csi(&machine, &provisioned).unwrap();
    let config: Value =
        serde_json::from_str(&desired.config.data.as_ref().unwrap()["vm.json"]).unwrap();
    assert_eq!(config["iscsi_disks"], json!([]));
    assert_eq!(
        config["block_disks"],
        json!([
            {"id":"root","path":"/dev/qrab/disk-root","read_only":false,"boot_index":0},
            {"id":"scratch","path":"/dev/qrab/disk-scratch","read_only":true,"boot_index":null}
        ])
    );
    let pod = serde_json::to_value(&desired.pod).unwrap();
    assert!(pod["spec"].get("nodeSelector").is_none());
    let volumes = pod["spec"]["volumes"].as_array().unwrap();
    let root = volumes.iter().find(|v| v["name"] == "disk-root").unwrap();
    assert_eq!(
        root["persistentVolumeClaim"],
        json!({"claimName":"test-vm-disk-root"})
    );
    let scratch = volumes
        .iter()
        .find(|v| v["name"] == "disk-scratch")
        .unwrap();
    assert_eq!(scratch["persistentVolumeClaim"]["readOnly"], true);
    assert_eq!(
        pod["spec"]["containers"][0]["volumeDevices"],
        json!([{"name":"disk-root","devicePath":"/dev/qrab/disk-root"},
               {"name":"disk-scratch","devicePath":"/dev/qrab/disk-scratch"}])
    );
    // No CHAP credentials, but the same owner gate and drain finalizer.
    assert!(!pod.to_string().contains("iscsi-auth"));
    assert_eq!(pod["metadata"]["finalizers"][0], "qrab.dev/iscsi-drain");
    assert_eq!(
        pod["spec"]["schedulingGates"][0]["name"],
        "qrab.dev/iscsi-owner"
    );
    // Only bound capacities reach the manager's growth file.
    assert_eq!(
        desired.pod.annotations()[resources::DISK_CAPACITY],
        r#"{"root":67108864}"#
    );
    assert!(resources::pod_matches(&desired.pod, &desired));
    // Growth is online: only the capacity annotation moves.
    let mut grown = provisioned.clone();
    grown.block[0].capacity_bytes *= 2;
    let bigger = render_csi(&machine, &grown).unwrap();
    assert!(resources::pod_matches(&desired.pod, &bigger));
    assert_eq!(
        bigger.pod.annotations()[resources::DISK_CAPACITY],
        r#"{"root":134217728}"#
    );
    // Every spec disk must be attached, in order.
    let mut missing = provisioned.clone();
    missing.block.pop();
    assert!(render_csi(&machine, &missing).is_err());
    missing.block.reverse();
    assert!(render_csi(&machine, &missing).is_err());
}
