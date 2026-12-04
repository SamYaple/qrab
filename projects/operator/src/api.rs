use kube::{CustomResource, CustomResourceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

fn memory() -> u32 {
    512
}
fn cpus() -> u32 {
    1
}
fn running() -> bool {
    true
}
fn boot_disk() -> String {
    "/opt/qrab/demo/boot.img".into()
}

#[derive(CustomResource, Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[kube(
    group = "qrab.dev",
    version = "v1alpha1",
    kind = "VirtualMachine",
    plural = "virtualmachines",
    namespaced,
    shortname = "qvm",
    status = "VirtualMachineStatus"
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VirtualMachineSpec {
    /// Existing filesystem PVC for UEFI/vTPM identity. Manual and unproven
    /// claims stay retained; a dashboard claim with exact matching launch
    /// provenance is owned by its VM and garbage collected with it.
    #[schemars(length(min = 1, max = 253))]
    pub state_volume_claim: String,
    /// Explicit read-only catalog PVC of approved virtual media. Mounted only
    /// into the manager; no file uploads, PVC creation or garbage collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_volume_claim: Option<String>,
    /// Explicit read-only approved firmware catalog PVC. Its root-owned sealed
    /// manifest and CODE artifacts must satisfy manager catalog validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_catalog_volume_claim: Option<String>,
    #[serde(default = "memory", rename = "memoryMiB")]
    #[schemars(with = "i32", range(min = 256, max = 1048576))]
    pub memory_mib: u32,
    #[serde(default = "cpus")]
    #[schemars(with = "i32", range(min = 1, max = 256))]
    pub cpus: u32,
    /// vCPU hot-plug ceiling fixed at boot. Defaults to 4x the booted count
    /// (at most 64). Growth beyond it, or changing it, restarts the VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<i32>", range(min = 1, max = 256))]
    pub max_cpus: Option<u32>,
    /// Memory hot-plug ceiling fixed at boot. Defaults to 4x the booted size
    /// (at most +64 GiB). Growth beyond it, or changing it, restarts the VM.
    #[serde(
        default,
        rename = "maxMemoryMiB",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<i32>", range(min = 256, max = 1048576))]
    pub max_memory_mib: Option<u32>,
    #[cfg(feature = "node-agent")]
    /// `tcg` (the default) emulates the CPU on any node. `kvm` runs on nodes
    /// labelled `qrab.dev/kvm=true`, where qrab-node-agent hands the manager a
    /// /dev/kvm descriptor, and enables vCPU hot-plug; without such a node the
    /// Pod stays Pending. Changing it restarts the VM.
    #[serde(default, skip_serializing_if = "Accelerator::is_tcg")]
    pub accelerator: Accelerator,
    /// Desired power state. While true the operator keeps a VM Pod and recreates
    /// it after exit or loss; a guest powered off inside it stays off until it
    /// is powered on again or a restartNonce change replaces the Pod. False
    /// deletes the Pod and keeps the VM off.
    #[serde(default = "running")]
    pub running: bool,
    /// Change this value to restart without discarding the retained identity.
    #[serde(default)]
    #[schemars(length(max = 128))]
    pub restart_nonce: String,
    /// Optional immutable manager image; defaults to the operator's release
    /// pin. It must be a digest of the repository the operator's
    /// QRAB_VM_IMAGE names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(
        pattern = r"^[a-z0-9]([a-z0-9.-]*[a-z0-9])?(:[0-9]+)?(/[a-z0-9._-]+)+@sha256:[a-f0-9]{64}$"
    ))]
    pub image: Option<String>,
    /// Read-only UEFI boot media: the immutable image ESP, or one safe .img/.iso
    /// basename in /var/lib/qrab-media when mediaVolumeClaim is configured.
    /// State, Secrets, nested paths and direct kernel boot are never selected.
    #[serde(default = "boot_disk")]
    #[schemars(length(min = 2, max = 148))]
    #[schemars(regex(
        pattern = r"^(/opt/qrab/demo/boot[.]img|/var/lib/qrab-media/[A-Za-z0-9][A-Za-z0-9._-]{0,123}[.](img|iso))$"
    ))]
    pub boot_disk: String,
    /// Select explicit secure-capable OVMF with SMM-protected variable flash.
    /// Key enrollment and requested enablement remain separate operations.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secure_boot_capable: bool,
    #[serde(default)]
    #[schemars(length(max = 8))]
    pub iscsi_disks: Vec<IscsiDisk>,
    /// Disks the operator provisions and grows through its configured disk
    /// backend: by default one VM-owned `volumeMode: Block` PVC per disk
    /// (CSI), or the iSCSI exports of another backend, whose CHAP credentials
    /// are generated into owned Secrets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 8))]
    pub disks: Vec<ProvisionedDisk>,
    /// The VM's first node. Required for iSCSI disks (hand-declared or
    /// provisioned by an iSCSI backend), which are node-pinned; optional for
    /// CSI disks, whose volumes carry their own topology.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_node: Option<String>,
    #[cfg(feature = "node-agent")]
    /// Guest NICs. Each is a kernel tap with vhost-net in its own restricted
    /// anchor Pod (`<vm>-nic-<name>-<node>`) on the VM Pod's node, built by
    /// qrab-node-agent; the anchor's IP, Cilium identity and security-group
    /// labels are the NIC's. NICs need the operator's QRAB_NIC_ADDRESS_RANGE.
    /// Adding a VM's first NIC or removing its last restarts it, unless it is a
    /// KVM VM with cloudInit; other NIC changes apply while it runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 4))]
    pub nics: Vec<Nic>,
    /// cloud-init NoCloud seed, attached as a read-only `cidata` disk.
    /// Opt-in; adding, changing or removing it restarts the VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_init: Option<CloudInit>,
}

/// The guest configures itself from this seed without any DHCP or metadata
/// service. meta-data carries `instance-id` (the VM UID) and `local-hostname`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudInit {
    /// Guest hostname, a DNS label. Defaults to the VM name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$"))]
    pub hostname: Option<String>,
    /// user-data passed through verbatim, at most 32 KiB. It is stored in
    /// the VM's operator-owned ConfigMap; reference no secret you would not
    /// put there. Absent means an empty `#cloud-config`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 32768))]
    pub user_data: Option<String>,
}

#[cfg(feature = "node-agent")]
/// A guest NIC. Guest traffic leaves through its anchor Pod, never the VM Pod.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Nic {
    #[schemars(regex(pattern = r"^[a-z0-9]([a-z0-9-]{0,13}[a-z0-9])?$"))]
    pub name: String,
    /// Each becomes the NIC Pod label `sg.qrab.dev/<group>: ""`
    /// for CiliumNetworkPolicies to select. Changes apply without a restart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 8))]
    pub security_groups: Vec<SecurityGroup>,
}

#[cfg(feature = "node-agent")]
/// A DNS label naming a security group.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(transparent)]
pub struct SecurityGroup(
    #[schemars(regex(pattern = r"^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$"))] pub String,
);

#[cfg(feature = "node-agent")]
/// Observed state of one guest NIC.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NicStatus {
    pub name: String,
    pub mac: String,
    pub pod_name: String,
    /// The guest's address: the NIC's pool address.
    pub ip: Option<String>,
    pub ready: bool,
    /// The address this NIC keeps across nodes (its one-address
    /// CiliumPodIPPool); the same as `ip`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

#[cfg(feature = "node-agent")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Accelerator {
    /// Portable emulation; the guest refuses hot-added vCPUs.
    #[default]
    Tcg,
    Kvm,
}

#[cfg(feature = "node-agent")]
impl Accelerator {
    pub fn is_tcg(&self) -> bool {
        *self == Self::Tcg
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcg => "tcg",
            Self::Kvm => "kvm",
        }
    }
}

fn password_key() -> String {
    "password".into()
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IscsiDisk {
    #[schemars(regex(pattern = r"^[a-z0-9]([a-z0-9-]{0,18}[a-z0-9])?$"))]
    pub id: String,
    pub portal: String,
    pub target: String,
    #[serde(default)]
    #[schemars(with = "i32", range(min = 0, max = 16383))]
    pub lun: u32,
    #[schemars(length(min = 1, max = 223))]
    pub username: String,
    pub password_secret: PasswordSecret,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<i32>", range(min = 0, max = 65535))]
    pub boot_index: Option<u32>,
}

/// An operator-provisioned disk. With the CSI backend it is the VM-owned
/// block PVC `<vm>-disk-<id>`; with an iSCSI backend, target, portal, CHAP
/// account and Secret are derived from the VM UID and disk ID. A CR cannot
/// point it at another volume or LUN.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProvisionedDisk {
    #[schemars(regex(pattern = r"^[a-z0-9]([a-z0-9-]{0,18}[a-z0-9])?$"))]
    pub id: String,
    /// Grow-only capacity, 16MiB..1TiB in whole MiB. Growth reaches the
    /// running guest online.
    #[schemars(with = "i64", range(min = 16777216, max = 1099511627776_i64))]
    pub size_bytes: u64,
    /// Immutable clone source; absent provisions a blank disk. With CSI it is
    /// the VolumeSnapshot or block PVC `image-<name>-g<generation>` in the
    /// VM's namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_image: Option<BaseImage>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<i32>", range(min = 0, max = 65535))]
    pub boot_index: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BaseImage {
    #[schemars(
        length(min = 1, max = 32),
        regex(pattern = r"^[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?$")
    )]
    pub name: String,
    #[schemars(range(min = 1, max = 999999))]
    pub generation: u32,
}

/// Observed state of one provisioned disk.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiskStatus {
    pub id: String,
    pub capacity_bytes: u64,
    /// CHAP credential generation; increments only after a verified fence.
    /// Always 0 for CSI disks.
    pub generation: u64,
    pub phase: String,
    /// `csi` for a block PVC; absent for a disk recorded before the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The CSI driver's resize progress or error, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PasswordSecret {
    pub name: String,
    #[serde(default = "password_key")]
    pub key: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VirtualMachineStatus {
    pub observed_generation: i64,
    pub phase: String,
    pub ready: bool,
    pub reason: String,
    pub message: String,
    pub pod_name: Option<String>,
    pub pod_uid: Option<String>,
    pub node_name: Option<String>,
    pub state_volume_uid: Option<String>,
    /// Recorded only after clean drain, before deleting the previous Pod.
    pub storage_released_pod_uid: Option<String>,
    /// Administrator acknowledgment of hard target fencing after unclean loss.
    pub storage_recovery: Option<String>,
    #[serde(default)]
    pub disks: Vec<DiskStatus>,
    /// In-place resource growth of the current Pod.
    pub resize: Option<ResizeStatus>,
    #[cfg(feature = "node-agent")]
    #[serde(default)]
    pub nics: Vec<NicStatus>,
    /// The state PVC holding the VM's UEFI/TPM identity now, when a live
    /// migration moved it off `spec.stateVolumeClaim`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_volume_claim: Option<String>,
    /// The node the VM runs on since its last live migration; replaces
    /// `spec.storageNode` as the scheduling pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement_node: Option<String>,
    /// `PoweredOff`: True while the VM is off (`spec.running=false`, or the
    /// guest powered off inside its Pod), Unknown when the read failed.
    #[serde(default)]
    pub conditions: Vec<VirtualMachineCondition>,
}

/// A Kubernetes-style status condition, as `kubectl wait --for=condition=`
/// reads it.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VirtualMachineCondition {
    #[serde(rename = "type")]
    pub type_: String,
    /// `True`, `False` or `Unknown`.
    pub status: String,
    pub reason: String,
    pub message: String,
    /// When `status` last changed; RFC 3339 at second precision.
    pub last_transition_time: String,
    pub observed_generation: i64,
}

/// The kubelet side of an in-place resize. `phase` is Applied, Proposed,
/// InProgress, Deferred, Infeasible or Error. The manager hot-adds guest
/// vCPUs/memory only after the applied cgroup limits have grown.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResizeStatus {
    pub phase: String,
    pub message: String,
    /// Guest size requested from the Pod's container resources.
    pub cpus: u32,
    #[serde(rename = "memoryMiB")]
    pub memory_mib: u32,
    /// Guest size whose limits the kubelet reports as applied.
    pub applied_cpus: Option<u32>,
    #[serde(rename = "appliedMemoryMiB")]
    pub applied_memory_mib: Option<u32>,
    /// Size and hot-plug ceilings this Pod's QEMU booted with.
    pub boot_cpus: u32,
    #[serde(rename = "bootMemoryMiB")]
    pub boot_memory_mib: u32,
    pub max_cpus: u32,
    #[serde(rename = "maxMemoryMiB")]
    pub max_memory_mib: u32,
}

/// The dashboard ServiceAccount, which may patch VMs only to power them on or
/// off and to add or remove its own finalizer.
pub const DASHBOARD_USER: &str = "system:serviceaccount:qrab:qrab-dashboard";

/// The dashboard's finalizer, added only when its group provider creates
/// per-VM access groups: it deletes them before the VM goes.
pub const DASHBOARD_FINALIZER: &str = "qrab.dev/access-groups";

/// A ValidatingAdmissionPolicy that refuses any dashboard update changing
/// anything but `spec.running` and its own finalizer. CEL cannot iterate a
/// CRD's typed object fields, so the policy names every other top-level spec
/// field from the CRD itself and is regenerated with it (checked by
/// `contrib/check-runtime.sh`). Each such field has a validation of its own,
/// so a field that a feature adds to the CRD adds whole lines to the policy's
/// JSON.
///
/// ```
/// let policy = qrab_operator::api::dashboard_update_policy();
/// let validations = policy["spec"]["validations"].as_array().unwrap();
/// let rules: Vec<&str> = validations
///     .iter()
///     .map(|v| v["expression"].as_str().unwrap())
///     .collect();
/// let cpus = rules
///     .iter()
///     .filter(|rule| rule.contains("object.spec.cpus == oldObject.spec.cpus"))
///     .count();
/// assert_eq!(cpus, 1);
/// assert!(rules.iter().all(|rule| !rule.contains("spec.running")));
/// let finalizers = rules.last().unwrap();
/// assert!(finalizers.contains("f != 'qrab.dev/access-groups'"));
/// ```
pub fn dashboard_update_policy() -> serde_json::Value {
    let crd = crd();
    let mut fields: Vec<&String> =
        crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]
            .as_object()
            .expect("spec properties")
            .keys()
            .filter(|field| field.as_str() != "running")
            .collect();
    fields.sort();
    let mut validations: Vec<serde_json::Value> = fields
        .iter()
        .map(|f| {
            serde_json::json!({
                "expression": format!(
                    "has(object.spec.{f}) == has(oldObject.spec.{f}) && (!has(object.spec.{f}) || object.spec.{f} == oldObject.spec.{f})"
                ),
                "message": format!(
                    "the dashboard may change only spec.running on an existing VirtualMachine, not spec.{f}"
                )
            })
        })
        .collect();
    let same = |key: &str| {
        format!(
            "(has(object.metadata.{key}) ? object.metadata.{key} : {{}}) == (has(oldObject.metadata.{key}) ? oldObject.metadata.{key} : {{}})"
        )
    };
    let others = |object: &str| {
        format!(
            "(has({object}.metadata.finalizers) ? {object}.metadata.finalizers : []).filter(f, f != '{DASHBOARD_FINALIZER}')"
        )
    };
    validations.extend([
        serde_json::json!({
            "expression": format!("{} && {}", same("labels"), same("annotations")),
            "message": "the dashboard may not change a VirtualMachine's labels or annotations"
        }),
        serde_json::json!({
            "expression": format!("{} == {}", others("object"), others("oldObject")),
            "message": format!("the dashboard may add or remove only its own finalizer {DASHBOARD_FINALIZER}")
        }),
    ]);
    serde_json::json!({
        "apiVersion": "admissionregistration.k8s.io/v1",
        "kind": "ValidatingAdmissionPolicy",
        "metadata": {"name": "qrab-dashboard-vm-updates"},
        "spec": {
            "failurePolicy": "Fail",
            "matchConstraints": {"resourceRules": [{
                "apiGroups": ["qrab.dev"], "apiVersions": ["v1alpha1"],
                "operations": ["UPDATE"], "resources": ["virtualmachines"]
            }]},
            "matchConditions": [{
                "name": "dashboard",
                "expression": format!("request.userInfo.username == '{DASHBOARD_USER}'")
            }],
            "validations": validations
        }
    })
}

pub fn crd() -> serde_json::Value {
    let mut value = serde_json::to_value(VirtualMachine::crd()).expect("CRD serializes");
    let mut columns = vec![
        serde_json::json!({"name":"Phase","type":"string","jsonPath":".status.phase"}),
        serde_json::json!({"name":"Ready","type":"boolean","jsonPath":".status.ready"}),
    ];
    columns.extend([
        serde_json::json!({"name":"Node","type":"string","jsonPath":".status.nodeName"}),
        serde_json::json!({"name":"Resize","type":"string","jsonPath":".status.resize.phase"}),
    ]);
    value["spec"]["versions"][0]["additionalPrinterColumns"] = columns.into();
    let mut rules = Vec::new();
    rules.extend([
        serde_json::json!({"rule":"size(self.metadata.name) <= 50", "message":"VM names must be at most 50 characters"}),
        serde_json::json!({"rule":"!has(oldSelf.spec.storageNode) || (has(self.spec.storageNode) && self.spec.storageNode == oldSelf.spec.storageNode)", "message":"storageNode is immutable; disk migration requires explicit fencing"}),
        serde_json::json!({"rule":"!has(self.spec.maxCpus) || self.spec.cpus <= self.spec.maxCpus", "message":"cpus must not exceed maxCpus"}),
        serde_json::json!({"rule":"!has(self.spec.maxMemoryMiB) || self.spec.memoryMiB <= self.spec.maxMemoryMiB", "message":"memoryMiB must not exceed maxMemoryMiB"}),
    ]);
    value["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["x-kubernetes-validations"] =
        rules.into();
    let disks = &mut value["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
        ["properties"]["iscsiDisks"];
    disks["x-kubernetes-list-type"] = serde_json::json!("map");
    disks["x-kubernetes-list-map-keys"] = serde_json::json!(["id"]);
    disks["items"]["x-kubernetes-validations"] = serde_json::json!([
        {"rule":"self.id == oldSelf.id && self.portal == oldSelf.portal && self.target == oldSelf.target && self.lun == oldSelf.lun", "message":"disk identity is immutable; use a new id for deliberate replacement"}
    ]);
    let provisioned = &mut value["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]
        ["spec"]["properties"]["disks"];
    provisioned["x-kubernetes-list-type"] = serde_json::json!("map");
    provisioned["x-kubernetes-list-map-keys"] = serde_json::json!(["id"]);
    provisioned["items"]["x-kubernetes-validations"] = serde_json::json!([
        {"rule":"self.sizeBytes >= oldSelf.sizeBytes", "message":"sizeBytes may only grow; disks are never shrunk"},
        {"rule":"has(self.baseImage) == has(oldSelf.baseImage) && (!has(self.baseImage) || self.baseImage == oldSelf.baseImage)", "message":"baseImage is immutable; use a new disk id for another source"}
    ]);
    if let Some(image) = provisioned["items"]["properties"]["baseImage"].as_object_mut() {
        image.remove("nullable");
    }
    #[cfg(feature = "node-agent")]
    {
        let nics = &mut value["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"]["nics"];
        nics["x-kubernetes-list-type"] = serde_json::json!("map");
        nics["x-kubernetes-list-map-keys"] = serde_json::json!(["name"]);
        nics["items"]["properties"]["securityGroups"]["x-kubernetes-list-type"] =
            serde_json::json!("set");
    }
    value["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]
        ["stateVolumeClaim"]["x-kubernetes-validations"] = serde_json::json!([
        {"rule":"self == oldSelf", "message":"stateVolumeClaim is immutable; identity migration must be deliberate"}
    ]);
    value["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["x-kubernetes-validations"] = serde_json::json!([
        {"rule":"self.bootDisk == '/opt/qrab/demo/boot.img' || (has(self.mediaVolumeClaim) && self.mediaVolumeClaim != '' && self.mediaVolumeClaim != self.stateVolumeClaim && !self.bootDisk.contains('..'))",
         "message":"bootDisk media requires a separate mediaVolumeClaim and a safe basename without '..'"}
    ]);
    // Optional means absent. Prune explicit null rather than pinning to it.
    for field in ["storageNode", "maxCpus", "maxMemoryMiB"] {
        let schema = value["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]
            ["spec"]["properties"][field]
            .as_object_mut()
            .expect("optional field schema");
        schema.remove("nullable");
        schema.remove("default");
    }
    value
}
